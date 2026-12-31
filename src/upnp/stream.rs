//! Playing a Loxone radio station (`tunein:station:…`, `custom:station:…`, a URL) on a
//! speaker's UPnP renderer, and the audioserver's relay for streams a renderer cannot take as
//! they are.
//!
//! Probed 2026-12-05 ([docs/speakers/README.md](../../docs/speakers/README.md), "UPnP
//! renderers"):
//! - **Naim Mu-so** fetches streams itself, HTTPS and Ogg FLAC included.
//! - **KEF LS60** closes the connection for internet radio URLs given directly, and plays them
//!   through the relay.
//! - **Beoplay M3** checks the stream server's `Content-Type` against its own list (it wants
//!   `audio/x-flac`, `audio/vnd.dlna.adts`): through the relay with the [`RelayProfile::Beo`]
//!   types.
//! - **KEF LSX** cannot fetch HTTPS or play Ogg FLAC: those go through the relay.
//!
//! No renderer plays HLS: such a station fails here, and the coordinator falls back to Cast.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::json;
use tracing::{debug, warn};

use super::{didl, ssdp, xml_escape, Renderer};
use crate::player_state::Mode;
use crate::speaker::{SpeakerPower, SpeakerStation, SpeakerStatus, StreamQuality};

/// Base URL of our 7091 server (`http://host:7091`), set once at startup.
static STREAM_RELAY: OnceLock<String> = OnceLock::new();

/// `id` of a cors-proxy URL that relays an audio stream (answered without chunking).
pub const STREAM_RELAY_ID: &str = "stream";

pub fn set_stream_relay(base: &str) {
    let _ = STREAM_RELAY.set(base.trim_end_matches('/').to_string());
}

pub fn stream_relay() -> Option<&'static str> {
    STREAM_RELAY.get().map(String::as_str)
}

/// How a relayed stream's `Content-Type` is answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayProfile {
    /// As the station sends it (Ogg FLAC repackaged as `audio/flac`).
    Plain,
    /// The names a Beoplay M3 accepts: `audio/x-flac`, `audio/vnd.dlna.adts`.
    Beo,
}

impl RelayProfile {
    /// Path segment after the relay path (`/cors-proxy/stream/beo`); none for plain.
    pub fn path_segment(self) -> &'static str {
        match self {
            Self::Plain => "",
            Self::Beo => "/beo",
        }
    }

    pub fn from_segment(segment: &str) -> Option<Self> {
        match segment {
            "" | "plain" => Some(Self::Plain),
            "beo" => Some(Self::Beo),
            _ => None,
        }
    }

    /// The `Content-Type` this profile answers for a stream of `content_type`.
    pub fn content_type(self, content_type: &str) -> String {
        let base = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match self {
            Self::Plain => content_type.to_string(),
            Self::Beo => match base.as_str() {
                "audio/flac" => "audio/x-flac".to_string(),
                "audio/aac" | "audio/aacp" | "audio/x-aac" => "audio/vnd.dlna.adts".to_string(),
                _ => content_type.to_string(),
            },
        }
    }
}

/// When a renderer gets a stream through the relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayPolicy {
    /// HTTPS, and Ogg FLAC (repackaged): the KEF LSX, the Naim Mu-so.
    WhenNeeded,
    /// Every stream (the LS60 refuses direct internet URLs; the M3 needs its own types).
    Always(RelayProfile),
}

/// The URL a renderer fetches a stream from, and its content type. With a relay known, the
/// stream's first bytes are read to recognise Ogg FLAC.
pub async fn fetch_target(
    http: &reqwest::Client,
    stream_url: &str,
    content_type: String,
    relay: Option<&str>,
    policy: RelayPolicy,
) -> (String, String) {
    let Some(base) = relay else {
        return (stream_url.to_string(), content_type);
    };
    // The relay repackages Ogg FLAC as FLAC, so such a stream is announced as FLAC.
    let ogg_flac = is_ogg_flac_stream(http, stream_url).await;
    // A stream behind a login plays through the relay, which logs in: the speaker never
    // sees the password.
    let login = crate::radio::stream_credentials(stream_url).await.is_some();
    let (relayed, profile) = match policy {
        RelayPolicy::Always(profile) => (true, profile),
        RelayPolicy::WhenNeeded => (
            login || ogg_flac || is_https(stream_url),
            RelayProfile::Plain,
        ),
    };
    if !relayed {
        return (stream_url.to_string(), content_type);
    }
    if ogg_flac {
        debug!("ogg flac stream relayed as flac");
    }
    let content_type = if ogg_flac {
        "audio/flac".to_string()
    } else {
        content_type
    };
    (
        relay_url(base, profile, stream_url),
        profile.content_type(&content_type),
    )
}

/// `{base}/cors-proxy/stream[/profile]/{signature}?url=…`: one parameter, as a KEF LSX drops
/// what follows a `&` in a URL, so the signature ([`crate::proxy_sign`]) is in the path.
pub fn relay_url(base: &str, profile: RelayProfile, url: &str) -> String {
    format!(
        "{base}{}{}/{}?url={}",
        crate::remote::STREAM_RELAY_PATH,
        profile.path_segment(),
        crate::proxy_sign::sign(url),
        urlencoding::encode(url.trim())
    )
}

pub fn is_https(url: &str) -> bool {
    url.trim_start()
        .to_ascii_lowercase()
        .starts_with("https://")
}

/// Whether a resolved stream is HLS, which no renderer plays.
pub fn is_hls(url: &str, content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.contains("mpegurl")
        || url
            .to_ascii_lowercase()
            .split('?')
            .next()
            .unwrap_or("")
            .ends_with(".m3u8")
}

/// Bytes of a stream read to recognise its format.
const STREAM_PROBE_BYTES: usize = 512;

/// Whether the stream at `url` is Ogg FLAC (Radio Paradise's FLAC stream is), from its first
/// bytes. Best effort: a stream that cannot be read now is taken as not Ogg FLAC.
pub async fn is_ogg_flac_stream(http: &reqwest::Client, url: &str) -> bool {
    let request = crate::radio::with_stream_credentials(http.get(url), url).await;
    let Ok(mut response) = request.send().await else {
        return false;
    };
    let mut head = Vec::new();
    while head.len() < STREAM_PROBE_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => head.extend_from_slice(&chunk),
            _ => break,
        }
    }
    crate::ogg_flac::is_ogg_flac(&head)
}

/// A stream this audioserver started on a renderer, shown while it plays and played again by
/// play.
#[derive(Clone, Debug, PartialEq)]
pub struct PlayedStream {
    pub audiopath: String,
    pub title: String,
    pub cover_url: String,
    pub url: String,
    pub content_type: String,
    /// Quality known before it plays, for a speaker that reports none ([`stream_quality`]).
    pub quality: Option<StreamQuality>,
}

/// Quality of a resolved stream: what its directory says, else FLAC when the relay or the
/// station's type says so (other types are guesses from the URL).
pub fn stream_quality(listed: Option<StreamQuality>, content_type: &str) -> Option<StreamQuality> {
    listed.or_else(|| {
        let flac = content_type.to_ascii_lowercase().contains("flac");
        flac.then(|| StreamQuality::from_codec(content_type, 0, 0, 0))
            .flatten()
    })
}

impl PlayedStream {
    /// The zone's station: played again from its Loxone audiopath.
    pub fn station(&self) -> SpeakerStation {
        SpeakerStation {
            audiopath: self.audiopath.clone(),
            media: json!({ "audiopath": self.audiopath }),
        }
    }
}

/// How long a stream may take to start before the renderer is taken not to play it.
const PLAY_START_TIMEOUT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(500);
/// Longest a radio play may take: waking the speaker, resolving the station, searching for the
/// renderer (a few SSDP rounds), retries while it wakes, and waiting for `PLAYING`.
pub const RADIO_PLAY_TIMEOUT: Duration = Duration::from_secs(60);
/// After a play, how long the speaker's own status may still show what played before, without
/// our stream being taken as replaced.
const PLAY_GRACE: Duration = Duration::from_secs(10);

/// Radio on one speaker's UPnP renderer (Naim Mu-so, KEF LS60, Beoplay M3). The renderer is
/// found by SSDP on the speaker's address the first time it is needed and kept: a Beoplay M3
/// often does not answer a search while its renderer keeps answering at the same address. After
/// a failed request it is searched for again, and the old one kept if nothing answers.
pub struct UpnpRadio {
    host: String,
    http: reqwest::Client,
    policy: RelayPolicy,
    renderer: Mutex<Option<Renderer>>,
    /// A request to the kept renderer failed: search again before the next one.
    stale: AtomicBool,
    /// How long a stream may take to reach `PLAYING`.
    play_start: Duration,
    played: Mutex<Option<(PlayedStream, Instant)>>,
}

impl UpnpRadio {
    pub fn new(host: &str, policy: RelayPolicy) -> Self {
        Self {
            host: host.to_string(),
            http: crate::net_util::http_client(super::REQUEST_TIMEOUT),
            policy,
            renderer: Mutex::new(None),
            stale: AtomicBool::new(false),
            play_start: PLAY_START_TIMEOUT,
            played: Mutex::new(None),
        }
    }

    /// A player whose renderer is known already.
    #[cfg(test)]
    pub fn with_renderer(host: &str, policy: RelayPolicy, renderer: Renderer) -> Self {
        let radio = Self::new(host, policy);
        *radio.renderer.lock().expect("renderer lock") = Some(renderer);
        radio
    }

    async fn renderer(&self) -> Result<Renderer> {
        let kept = self.renderer.lock().expect("renderer lock").clone();
        if let Some(renderer) = &kept {
            if !self.stale.load(Ordering::Relaxed) {
                return Ok(renderer.clone());
            }
        }
        match ssdp::find_renderer(&self.http, &self.host).await {
            Some(found) => {
                self.stale.store(false, Ordering::Relaxed);
                *self.renderer.lock().expect("renderer lock") = Some(found.clone());
                Ok(found)
            }
            None => kept.context("no upnp renderer found on the speaker"),
        }
    }

    pub fn played(&self) -> Option<PlayedStream> {
        self.played
            .lock()
            .expect("played lock")
            .as_ref()
            .map(|(stream, _)| stream.clone())
    }

    fn played_recently(&self) -> bool {
        self.played
            .lock()
            .expect("played lock")
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() < PLAY_GRACE)
    }

    /// Something else plays now, or the speaker went to standby: show and replay nothing.
    pub fn forget(&self) {
        *self.played.lock().expect("played lock") = None;
    }

    /// Show our stream in a status read from the speaker's own API. `renderer_source`: the
    /// speaker reports its UPnP renderer as the source (StreamUnlimited `serviceID: UPnP`,
    /// B&O `dlna:…`). Ours is recognised by the DIDL title it was sent with (an LS60 does not
    /// report the stream URL). Stopped by pause, it shows as paused, and play restarts it.
    pub fn present(&self, status: &mut SpeakerStatus, renderer_source: bool) {
        let Some(played) = self.played() else {
            return;
        };
        if status.power == SpeakerPower::Standby {
            // Standby forgets the stream on the speaker too; the zone's last played station
            // wakes it again.
            self.forget();
            return;
        }
        let ours = renderer_source && status.title == played.title;
        let idle = !matches!(status.mode, Some(Mode::Play) | Some(Mode::Pause));
        // After a stop the speaker shows the renderer, or nothing, until something else plays.
        let stopped_here = idle && (renderer_source || status.title.is_empty());
        if !ours && !stopped_here {
            if !self.played_recently() {
                self.forget();
            }
            return;
        }
        status.title = played.title.clone();
        status.station_name = played.title.clone();
        status.artist.clear();
        status.album.clear();
        if !played.cover_url.is_empty() || status.cover_url.is_empty() {
            status.cover_url = played.cover_url.clone();
        }
        status.live = true;
        status.duration_s = 0;
        status.position_s = 0;
        status.station = Some(Arc::new(played.station()));
        status.track_path.clear();
        // What the speaker measures beats what the directory lists.
        status.quality = status.quality.take().or_else(|| played.quality.clone());
        if idle {
            status.mode = Some(Mode::Pause);
        }
    }

    /// Resolve a Loxone radio audiopath and play it. `woke`: the speaker was just woken, so
    /// the play is sent again while it does not take it yet (until `wake_timeout`). Fails for
    /// a stream no renderer plays (HLS) and when the renderer does not start it.
    pub async fn play_audiopath(
        &self,
        audiopath: &str,
        woke: bool,
        wake_timeout: Duration,
    ) -> Result<()> {
        let resolved = crate::radio::resolve_radio_audiopath(audiopath).await?;
        if is_hls(&resolved.stream_url, &resolved.content_type) {
            bail!("hls stream: the speaker's renderer cannot play it");
        }
        let (url, content_type) = fetch_target(
            &self.http,
            &resolved.stream_url,
            resolved.content_type,
            stream_relay(),
            self.policy,
        )
        .await;
        let title = if resolved.title.is_empty() {
            audiopath.to_string()
        } else {
            resolved.title
        };
        let stream = PlayedStream {
            audiopath: audiopath.to_string(),
            title,
            cover_url: resolved.cover_url.unwrap_or_default(),
            url,
            quality: stream_quality(resolved.quality, &content_type),
            content_type,
        };
        self.play_stream(&stream, woke, wake_timeout).await
    }

    /// Play: restart our stream (stopped by pause) unless the renderer still plays it.
    pub async fn resume(&self) -> Result<()> {
        let Some(stream) = self.played() else {
            bail!("no stream to resume");
        };
        let renderer = self.renderer().await?;
        if renderer
            .transport_state(&self.http)
            .await
            .is_ok_and(|s| s == "PLAYING")
        {
            return Ok(());
        }
        self.play_stream(&stream, false, Duration::ZERO).await
    }

    /// Pause: stop our stream (live radio has no pause). It stays kept, so play restarts it.
    pub async fn stop(&self) -> Result<()> {
        let renderer = self.renderer().await?;
        let result = renderer.av(&self.http, "Stop", "").await.map(|_| ());
        if result.is_err() {
            self.stale.store(true, Ordering::Relaxed);
        }
        result
    }

    async fn play_stream(
        &self,
        stream: &PlayedStream,
        woke: bool,
        wake_timeout: Duration,
    ) -> Result<()> {
        let renderer = self.renderer().await?;
        let metadata = didl(
            &stream.title,
            &stream.cover_url,
            &stream.url,
            &stream.content_type,
        );
        let set_uri = format!(
            "<CurrentURI>{}</CurrentURI><CurrentURIMetaData>{}</CurrentURIMetaData>",
            xml_escape(&stream.url),
            xml_escape(&metadata)
        );
        let deadline = Instant::now() + wake_timeout;
        loop {
            let attempt = async {
                renderer
                    .av(&self.http, "SetAVTransportURI", &set_uri)
                    .await?;
                renderer.av(&self.http, "Play", "<Speed>1</Speed>").await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            match attempt {
                Ok(()) => break,
                Err(e) if !woke || Instant::now() >= deadline => {
                    self.stale.store(true, Ordering::Relaxed);
                    return Err(e);
                }
                Err(e) => {
                    debug!(host = %self.host, error = %e, "upnp play after wake refused; retrying");
                    tokio::time::sleep(POLL).await;
                }
            }
        }
        *self.played.lock().expect("played lock") = Some((stream.clone(), Instant::now()));
        if !self.reaches_playing(&renderer, self.play_start).await {
            self.forget();
            warn!(host = %self.host, "speaker did not start the stream over upnp");
            bail!("the speaker's renderer did not start the stream");
        }
        Ok(())
    }

    /// Whether the transport reaches `PLAYING` within `timeout` (`TRANSITIONING` is not
    /// enough: a renderer shows it for a stream it then cannot play).
    async fn reaches_playing(&self, renderer: &Renderer, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        loop {
            if renderer
                .transport_state(&self.http)
                .await
                .is_ok_and(|s| s == "PLAYING")
            {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_beo_profile_uses_the_m3s_names() {
        let beo = RelayProfile::Beo;
        assert_eq!(beo.content_type("audio/flac"), "audio/x-flac");
        assert_eq!(beo.content_type("audio/aac"), "audio/vnd.dlna.adts");
        assert_eq!(
            beo.content_type("audio/aacp; charset=x"),
            "audio/vnd.dlna.adts"
        );
        assert_eq!(beo.content_type("audio/mpeg"), "audio/mpeg");
        assert_eq!(RelayProfile::Plain.content_type("audio/flac"), "audio/flac");
        assert_eq!(RelayProfile::from_segment("beo"), Some(RelayProfile::Beo));
        assert_eq!(RelayProfile::from_segment(""), Some(RelayProfile::Plain));
        assert_eq!(RelayProfile::from_segment("x"), None);
    }

    #[test]
    fn relay_urls_carry_one_parameter() {
        let base = "http://10.0.0.2:7091";
        let url = "https://example.org/a?b=1&c=2";
        assert_eq!(
            relay_url(base, RelayProfile::Plain, url),
            format!(
                "http://10.0.0.2:7091/cors-proxy/stream/{}?url=https%3A%2F%2Fexample.org%2Fa%3Fb%3D1%26c%3D2",
                crate::proxy_sign::sign(url)
            )
        );
        assert_eq!(
            relay_url(base, RelayProfile::Beo, "http://x/"),
            format!(
                "http://10.0.0.2:7091/cors-proxy/stream/beo/{}?url=http%3A%2F%2Fx%2F",
                crate::proxy_sign::sign("http://x/")
            )
        );
    }

    #[tokio::test]
    async fn always_relayed_streams_get_the_profiles_type() {
        let http = reqwest::Client::new();
        let (url, ct) = fetch_target(
            &http,
            "http://127.0.0.1:9/aac",
            "audio/aac".into(),
            Some("http://10.0.0.2:7091"),
            RelayPolicy::Always(RelayProfile::Beo),
        )
        .await;
        assert!(url.starts_with("http://10.0.0.2:7091/cors-proxy/stream/beo/"));
        assert_eq!(ct, "audio/vnd.dlna.adts");
        // HTTPS is relayed when needed; no relay known: as it is.
        let (url, _) = fetch_target(
            &http,
            "https://127.0.0.1:9/x",
            "audio/mpeg".into(),
            Some("http://r"),
            RelayPolicy::WhenNeeded,
        )
        .await;
        assert_eq!(
            url,
            relay_url("http://r", RelayProfile::Plain, "https://127.0.0.1:9/x")
        );
        let (url, _) = fetch_target(
            &http,
            "https://s/x",
            "audio/mpeg".into(),
            None,
            RelayPolicy::WhenNeeded,
        )
        .await;
        assert_eq!(url, "https://s/x");
    }

    #[tokio::test]
    async fn an_ogg_flac_station_goes_through_the_relay_when_needed() {
        use axum::{routing::get, Router};
        let (ogg, _) = crate::ogg_flac::sample_stream();
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", upstream.local_addr().unwrap());
        tokio::spawn(async move {
            let station = Router::new()
                .route("/flac", get(move || async move { ogg.clone() }))
                .route("/mp3", get(|| async { b"ID3\x04\x00 mp3 frames".to_vec() }));
            axum::serve(upstream, station).await.unwrap()
        });
        let http = reqwest::Client::new();
        let relay = Some("http://10.0.0.2:7091");
        let when_needed = RelayPolicy::WhenNeeded;

        let flac = format!("{base}/flac");
        let (url, content_type) =
            fetch_target(&http, &flac, "audio/mpeg".into(), relay, when_needed).await;
        assert!(
            url.starts_with("http://10.0.0.2:7091/cors-proxy/stream/"),
            "{url}"
        );
        assert!(
            !url.contains('&'),
            "the LSX drops what follows a '&': {url}"
        );
        assert_eq!(content_type, "audio/flac");

        // Ogg FLAC for the M3: repackaged, and named the way it accepts.
        let beo = RelayPolicy::Always(RelayProfile::Beo);
        let (_, content_type) = fetch_target(&http, &flac, "audio/ogg".into(), relay, beo).await;
        assert_eq!(content_type, "audio/x-flac");

        // Other streams over plain HTTP are fetched directly.
        let mp3 = format!("{base}/mp3");
        let (url, content_type) =
            fetch_target(&http, &mp3, "audio/mpeg".into(), relay, when_needed).await;
        assert_eq!(
            (url.as_str(), content_type.as_str()),
            (mp3.as_str(), "audio/mpeg")
        );
        // No relay known: nothing to repackage through.
        let (url, _) = fetch_target(&http, &flac, String::new(), None, when_needed).await;
        assert_eq!(url, flac);
    }

    /// A renderer on `/AVTransport/ctrl` that records actions; `plays`: whether `Play` reaches
    /// `PLAYING`.
    async fn fake_renderer(plays: bool) -> (UpnpRadio, Arc<Mutex<Vec<String>>>) {
        use axum::{http::HeaderMap, routing::post, Router};
        let actions = Arc::new(Mutex::new(Vec::<String>::new()));
        let state = Arc::new(Mutex::new("NO_MEDIA_PRESENT".to_string()));
        let (log, transport) = (actions.clone(), state.clone());
        let app = Router::new().route(
            "/AVTransport/ctrl",
            post(move |headers: HeaderMap| {
                let (log, transport) = (log.clone(), transport.clone());
                async move {
                    let action = headers["SOAPACTION"]
                        .to_str()
                        .unwrap()
                        .trim_matches('"')
                        .split('#')
                        .nth(1)
                        .unwrap()
                        .to_string();
                    let mut state = transport.lock().unwrap();
                    match action.as_str() {
                        "GetTransportInfo" => {
                            return format!(
                                "<CurrentTransportState>{state}</CurrentTransportState>"
                            )
                        }
                        "SetAVTransportURI" | "Stop" => *state = "STOPPED".into(),
                        "Play" if plays => *state = "PLAYING".into(),
                        "Play" => *state = "TRANSITIONING".into(),
                        _ => {}
                    }
                    log.lock().unwrap().push(action);
                    String::new()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut radio = UpnpRadio::with_renderer(
            "127.0.0.1",
            RelayPolicy::WhenNeeded,
            Renderer::fixed_v1(&base),
        );
        radio.play_start = Duration::from_millis(600);
        (radio, actions)
    }

    const STATION: &str = "http://127.0.0.1:9/live.mp3";

    #[tokio::test]
    async fn a_station_plays_pause_stops_it_and_play_starts_it_again() {
        let (radio, actions) = fake_renderer(true).await;
        radio
            .play_audiopath(STATION, false, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(radio.played().unwrap().audiopath, STATION);
        radio.stop().await.unwrap();
        radio.resume().await.unwrap();
        // Still playing: play does not restart it.
        radio.resume().await.unwrap();
        assert_eq!(
            *actions.lock().unwrap(),
            [
                "SetAVTransportURI",
                "Play",
                "Stop",
                "SetAVTransportURI",
                "Play"
            ]
        );
    }

    #[tokio::test]
    async fn a_stream_the_renderer_does_not_start_fails_and_is_not_kept() {
        let (radio, _) = fake_renderer(false).await;
        let played = radio.play_audiopath(STATION, false, Duration::ZERO).await;
        assert!(played.is_err());
        assert!(radio.played().is_none());
        assert!(radio.resume().await.is_err(), "nothing to resume");
    }

    #[tokio::test]
    async fn hls_is_not_sent_to_the_renderer() {
        let (radio, actions) = fake_renderer(true).await;
        let played = radio
            .play_audiopath("http://127.0.0.1:9/live/index.m3u8", false, Duration::ZERO)
            .await;
        assert!(played.unwrap_err().to_string().contains("hls"));
        assert!(actions.lock().unwrap().is_empty());
    }

    fn playing(title: &str, mode: Option<Mode>) -> SpeakerStatus {
        SpeakerStatus {
            power: SpeakerPower::On,
            mode,
            title: title.into(),
            artist: "Artist".into(),
            duration_s: 300,
            position_s: 12,
            ..Default::default()
        }
    }

    fn radio_with(stream: &PlayedStream, at: Instant) -> UpnpRadio {
        let radio = UpnpRadio::new("10.0.0.5", RelayPolicy::WhenNeeded);
        *radio.played.lock().unwrap() = Some((stream.clone(), at));
        radio
    }

    fn stream() -> PlayedStream {
        PlayedStream {
            audiopath: "tunein:station:s1".into(),
            title: "Radio 2".into(),
            cover_url: "http://example.org/c.png".into(),
            url: "http://example.org/live".into(),
            content_type: "audio/mpeg".into(),
            quality: StreamQuality::from_codec("audio/mpeg", 192, 0, 0),
        }
    }

    #[test]
    fn our_stream_shows_as_live_radio_with_its_station() {
        let radio = radio_with(&stream(), Instant::now());
        let mut status = playing("Radio 2", Some(Mode::Play));
        radio.present(&mut status, true);
        assert_eq!(status.station_name, "Radio 2");
        assert!(status.live);
        assert_eq!((status.duration_s, status.position_s), (0, 0));
        assert_eq!(status.artist, "");
        assert_eq!(status.cover_url, "http://example.org/c.png");
        let station = status.station.unwrap();
        assert_eq!(station.audiopath, "tunein:station:s1");
        assert_eq!(station.media, json!({ "audiopath": "tunein:station:s1" }));

        // Stopped by pause (the renderer still reported, or a cleared player): paused.
        for (title, renderer) in [("Radio 2", true), ("", false)] {
            let mut status = playing(title, None);
            radio.present(&mut status, renderer);
            assert_eq!(status.mode, Some(Mode::Pause));
            assert!(status.station.is_some());
        }
    }

    #[test]
    fn a_stream_shows_the_listed_quality_until_the_speaker_measures_it() {
        let radio = radio_with(&stream(), Instant::now());
        let detail = |status: &SpeakerStatus| status.quality.as_ref().unwrap().text().detail;
        let mut status = playing("Radio 2", Some(Mode::Play));
        radio.present(&mut status, true);
        assert_eq!(detail(&status), "192 kbps");
        let mut status = playing("Radio 2", Some(Mode::Play));
        status.quality = StreamQuality::from_codec("mp3", 192, 44_100, 16);
        radio.present(&mut status, true);
        assert_eq!(detail(&status), "192 kbps, 44.1 kHz");

        assert_eq!(stream_quality(None, "audio/mpeg"), None, "a guessed type");
        let flac = stream_quality(None, "audio/x-flac").unwrap();
        assert_eq!(flac.text().label, "FLAC");
    }

    #[test]
    fn something_else_playing_replaces_our_stream() {
        let long_ago = Instant::now() - PLAY_GRACE * 2;
        let radio = radio_with(&stream(), long_ago);
        let mut status = playing("Some Song", Some(Mode::Play));
        radio.present(&mut status, false);
        assert_eq!(status.title, "Some Song");
        assert!(status.station.is_none());
        assert!(radio.played().is_none());

        // Right after a play, the speaker may still report what played before.
        let radio = radio_with(&stream(), Instant::now());
        radio.present(&mut playing("Some Song", Some(Mode::Play)), false);
        assert!(radio.played().is_some());

        // Standby forgets it too.
        let radio = radio_with(&stream(), Instant::now());
        let mut asleep = SpeakerStatus {
            power: SpeakerPower::Standby,
            ..Default::default()
        };
        radio.present(&mut asleep, false);
        assert!(radio.played().is_none());
    }

    /// Plays a station on a real speaker through its backend (wakes it, starts playback):
    /// `UPNP_LIVE=<host>:<kef_stream800|naim_stream800|beo|kef_legacy> UPNP_STATION=<audiopath>
    /// cargo test live_upnp_radio -- --ignored --nocapture`. With `UPNP_RELAY=http://<host>:7091`
    /// (a running audioserver) streams are relayed as in the daemon, and with `UPNP_PLAY_SECS`
    /// it plays longer.
    #[tokio::test]
    #[ignore = "needs a real speaker on the LAN; starts playback"]
    async fn live_upnp_radio() {
        use crate::speaker::{connect_backend, SpeakerKind};
        if let Ok(relay) = std::env::var("UPNP_RELAY") {
            set_stream_relay(&relay);
        }
        let target = std::env::var("UPNP_LIVE").expect("UPNP_LIVE=<host>:<kind>");
        let (host, kind) = target.rsplit_once(':').expect("<host>:<kind>");
        let kind: SpeakerKind = kind.parse().expect("speaker kind");
        let station = std::env::var("UPNP_STATION").expect("UPNP_STATION=<audiopath>");
        let backend = connect_backend(kind, host).expect("backend");
        let started = Instant::now();
        let at = || started.elapsed().as_secs_f32();
        let show = |label: &str, s: Result<SpeakerStatus>| match s {
            Ok(s) => println!(
                "{:>5.1}s {label}: {:?} {:?} {} {:?} live={} station={:?}",
                at(),
                s.power,
                s.mode,
                s.source,
                s.title,
                s.live,
                s.station.map(|st| st.audiopath.clone())
            ),
            Err(e) => println!("{:>5.1}s {label}: {e:#}", at()),
        };
        show("before", backend.status().await);
        let media = json!({ "audiopath": station });
        println!(
            "{:>5.1}s play: {:?}",
            at(),
            backend.play_station(&media).await
        );
        // `UPNP_PLAY_SECS`: how long to watch it play (default 4).
        let secs: u32 = std::env::var("UPNP_PLAY_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4);
        for _ in 0..secs {
            show("playing", backend.status().await);
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        println!("{:>5.1}s pause: {:?}", at(), backend.pause().await);
        tokio::time::sleep(Duration::from_secs(2)).await;
        show("paused", backend.status().await);
        println!("{:>5.1}s play: {:?}", at(), backend.play().await);
        tokio::time::sleep(Duration::from_secs(2)).await;
        show("resumed", backend.status().await);
        println!("{:>5.1}s stop: {:?}", at(), backend.pause().await);
    }

    #[test]
    fn hls_is_recognised() {
        assert!(is_hls("https://x/live/playlist.m3u8", "audio/mpeg"));
        assert!(is_hls("https://x/live", "application/vnd.apple.mpegurl"));
        assert!(is_hls("https://x/live.m3u8?token=1", ""));
        assert!(!is_hls("https://x/live.mp3", "audio/mpeg"));
    }
}
