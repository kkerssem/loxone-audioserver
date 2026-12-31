//! KEF first generation (LSX, LS50 Wireless): two local APIs.
//!
//! - **Control, TCP 50001** (binary, documented by aiokef): reads are `[0x47, reg, 0x80]`,
//!   answered `[0x52, reg, 0x81, value, checksum]`; writes are `[0x53, reg, 0x81, value]`,
//!   answered `[0x52, 0x11, 0xff]`. Registers: `0x30` source (input, standby timer, L/R, off
//!   bit), `0x25` volume (0–100, +128 muted). The speaker answers in standby, and selecting an
//!   input wakes it (about 10 s on an LSX). It takes **one client at a time** (a second
//!   connection is refused), and the KEF Control app needs that slot too: each burst of
//!   requests opens a connection and closes it again, and a refused connect is retried.
//!   Opening one takes about a second, a request on it about 0.1 s.
//! - **Playback, UPnP AVTransport on :8080** (`/AVTransport/ctrl`): `SetAVTransportURI` + `Play`
//!   plays a stream URL; `GetTransportInfo` / `GetPositionInfo` report the state and echo the
//!   DIDL title sent with the URL. Live radio cannot be paused (`Pause` answers HTTP 500), so
//!   pause stops it and play restarts it.
//!
//! Radio stations play here from their Loxone audiopath (`tunein:station:…`, `custom:…`, a
//! URL), resolved to a fresh stream URL each time. Verified on an LSX, 2026-12-05.
//!
//! The LSX cannot fetch HTTPS (`SetAVTransportURI` answers HTTP 500 "Invalid Args Value"), and
//! most TuneIn streams are HTTPS: those go through the audioserver's own 7091 `cors-proxy`,
//! which relays the stream as plain HTTP (verified with the same station over a relay).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::{debug, warn};

use super::{SpeakerBackend, SpeakerPower, SpeakerStatus, StreamQuality};
use crate::upnp::stream::{fetch_target, stream_quality, stream_relay, PlayedStream, RelayPolicy};
use crate::upnp::{self, hms_seconds, transport_mode, xml_escape, xml_field};

const CONTROL_PORT: u16 = super::discovery::KEF_LEGACY_PORT;
const UPNP_PORT: u16 = 8080;

const REG_SOURCE: u8 = 0x30;
const REG_VOLUME: u8 = 0x25;
const OFF_BIT: u8 = 0x80;
const MUTE_BIT: u8 = 0x80;
/// Standby timer (`0x30`) and speaker orientation (`0x40`) bits, kept when changing input.
const KEEP_BITS: u8 = 0x70;
const INPUT_WIFI: u8 = 2;

/// How long a stream may take to start before the speaker is taken not to play it (a live
/// stream starts within about 1.5 s on an LSX).
const PLAY_START_TIMEOUT: Duration = Duration::from_secs(8);

/// One control burst: connecting (with retries while another client holds the port) and
/// its requests.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
/// Pause before connecting again while the port is taken: by another client (the KEF Control
/// app), or by our own previous connection, which the speaker frees about 0.13 s after it is
/// closed (LSX, 2026-12-05). A longer pause made every volume step wait for it.
const CONTROL_BUSY_RETRY: Duration = Duration::from_millis(50);
/// One UPnP request.
const UPNP_TIMEOUT: Duration = upnp::REQUEST_TIMEOUT;

/// How a stream play waits for a speaker it had to wake first.
#[derive(Clone, Copy, Debug)]
struct WakeTiming {
    /// Longest wait for the speaker to report on, and then to take the play.
    timeout: Duration,
    retry: Duration,
}

impl WakeTiming {
    const DEFAULT: Self = Self {
        timeout: Duration::from_secs(20),
        retry: Duration::from_millis(750),
    };
}

pub struct KefLegacy {
    control_addr: String,
    /// The LSX renderer: fixed paths on :8080, version 1 services.
    renderer: upnp::Renderer,
    http: reqwest::Client,
    /// Serializes control bursts: the speaker takes one connection at a time.
    control: tokio::sync::Mutex<()>,
    stream: Mutex<Option<PlayedStream>>,
    wake: WakeTiming,
}

impl KefLegacy {
    pub fn new(host: &str) -> Self {
        Self::with_endpoints(
            format!("{host}:{CONTROL_PORT}"),
            format!("http://{host}:{UPNP_PORT}"),
        )
    }

    fn with_endpoints(control_addr: String, upnp_base: String) -> Self {
        Self {
            control_addr,
            renderer: upnp::Renderer::fixed_v1(&upnp_base),
            http: crate::net_util::http_client(UPNP_TIMEOUT),
            control: tokio::sync::Mutex::new(()),
            stream: Mutex::new(None),
            wake: WakeTiming::DEFAULT,
        }
    }

    /// Send control messages on one new connection, read a reply to each, and close it again
    /// so the KEF Control app can connect.
    async fn exchange(&self, messages: &[&[u8]]) -> Result<Vec<Vec<u8>>> {
        let _burst = self.control.lock().await;
        tokio::time::timeout(CONTROL_TIMEOUT, async {
            let mut stream = loop {
                match TcpStream::connect(&self.control_addr).await {
                    Ok(stream) => break stream,
                    // Another client holds the port: try again shortly.
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                        tokio::time::sleep(CONTROL_BUSY_RETRY).await;
                    }
                    Err(e) => return Err(anyhow::Error::new(e)),
                }
            };
            let mut replies = Vec::with_capacity(messages.len());
            for message in messages {
                stream.write_all(message).await?;
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    bail!("connection closed");
                }
                replies.push(buf[..n].to_vec());
            }
            Ok(replies)
        })
        .await
        .map_err(|_| anyhow!("timed out"))
        .and_then(|r| r)
        .map_err(|e| e.context("kef control"))
    }

    /// Source and volume bytes, in one burst.
    async fn read_source_and_volume(&self) -> Result<(u8, u8)> {
        let replies = self
            .exchange(&[&[0x47, REG_SOURCE, 0x80], &[0x47, REG_VOLUME, 0x80]])
            .await?;
        let value = |register, reply: &Vec<u8>| {
            register_value(register, reply)
                .ok_or_else(|| anyhow!("kef control: unexpected reply {reply:02x?}"))
        };
        Ok((
            value(REG_SOURCE, &replies[0])?,
            value(REG_VOLUME, &replies[1])?,
        ))
    }

    async fn read_register(&self, register: u8) -> Result<u8> {
        let reply = self.exchange(&[&[0x47, register, 0x80]]).await?.remove(0);
        register_value(register, &reply)
            .ok_or_else(|| anyhow!("kef control: unexpected reply {reply:02x?}"))
    }

    async fn write_register(&self, register: u8, value: u8) -> Result<()> {
        let reply = self
            .exchange(&[&[0x53, register, 0x81, value]])
            .await?
            .remove(0);
        if !reply.windows(3).any(|w| w == [0x52, 0x11, 0xff]) {
            bail!("kef control: write refused {reply:02x?}");
        }
        Ok(())
    }

    async fn soap(&self, action: &str, args: &str) -> Result<String> {
        self.renderer.av(&self.http, action, args).await
    }

    async fn transport_state(&self) -> Result<String> {
        self.renderer.transport_state(&self.http).await
    }

    /// Wake the speaker into Wi-Fi (the input UPnP plays on), keeping its standby timer and
    /// orientation. Returns whether it had to wake or switch input.
    async fn wake_to_wifi(&self) -> Result<bool> {
        let source = self.read_register(REG_SOURCE).await?;
        if is_on(source) && input_code(source) == INPUT_WIFI {
            return Ok(false);
        }
        self.write_register(REG_SOURCE, source_byte(source, INPUT_WIFI, true))
            .await?;
        let deadline = Instant::now() + self.wake.timeout;
        while Instant::now() < deadline {
            if self
                .read_register(REG_SOURCE)
                .await
                .is_ok_and(|s| is_on(s) && input_code(s) == INPUT_WIFI)
            {
                return Ok(true);
            }
            tokio::time::sleep(self.wake.retry).await;
        }
        debug!(addr = %self.control_addr, "kef speaker not on after wake timeout");
        Ok(true)
    }

    /// Play a stream URL, after waking the speaker; a speaker that just woke may refuse the
    /// URL or not play it yet, so it is sent again until it plays or the timeout passes.
    ///
    /// Not [`crate::upnp::stream::UpnpRadio`]: the LSX must be woken into its Wi-Fi input first and
    /// then refuses or drops the URL for a while, which needs this retry loop, and its renderer
    /// is fixed (port 8080) rather than found by SSDP. A stream it cannot play is only logged,
    /// with no `SpeakerEvent::RadioFailed`: the LSX has no Cast to fall back to (see
    /// docs/radio-cast.md).
    async fn play_stream(&self, stream: &PlayedStream) -> Result<()> {
        let woke = self.wake_to_wifi().await?;
        let metadata = upnp::didl(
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
        let deadline = Instant::now() + self.wake.timeout;
        let mut playing = false;
        loop {
            let attempt = async {
                self.soap("SetAVTransportURI", &set_uri).await?;
                self.soap("Play", "<Speed>1</Speed>").await?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            match attempt {
                Ok(()) if !woke => break,
                Ok(()) => {
                    if self.starts_playing().await {
                        playing = true;
                        break;
                    }
                }
                Err(e) if Instant::now() >= deadline || !woke => return Err(e),
                Err(e) => debug!(error = %e, "play after wake refused; retrying"),
            }
            if Instant::now() >= deadline {
                debug!(addr = %self.control_addr, "woken kef speaker did not start playing");
                break;
            }
            tokio::time::sleep(self.wake.retry).await;
        }
        // The speaker takes any URL and only then finds it cannot play it (an Ogg FLAC
        // stream not relayed, an unsupported codec): it stays stopped without an error.
        if !playing
            && !self
                .reaches_playing(self.wake.timeout.min(PLAY_START_TIMEOUT))
                .await
        {
            warn!(
                addr = %self.control_addr,
                audiopath = %stream.audiopath,
                "kef speaker did not start the stream; its format may not be supported"
            );
        }
        *self.stream.lock().expect("stream lock") = Some(stream.clone());
        Ok(())
    }

    /// Whether the transport reaches `PLAYING` / `TRANSITIONING` within `timeout`.
    async fn plays_within(&self, timeout: Duration) -> bool {
        self.transport_reaches(timeout, &["PLAYING", "TRANSITIONING"])
            .await
    }

    /// Whether the transport reaches `PLAYING` within `timeout`. `TRANSITIONING` is not
    /// enough here: the LSX shows it briefly for a stream it then cannot play.
    async fn reaches_playing(&self, timeout: Duration) -> bool {
        self.transport_reaches(timeout, &["PLAYING"]).await
    }

    async fn transport_reaches(&self, timeout: Duration, states: &[&str]) -> bool {
        let until = Instant::now() + timeout;
        loop {
            if let Ok(state) = self.transport_state().await {
                if states.contains(&state.as_str()) {
                    return true;
                }
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(self.wake.retry).await;
        }
    }

    /// Whether the transport reaches `PLAYING` / `TRANSITIONING` within a few seconds.
    async fn starts_playing(&self) -> bool {
        self.plays_within(self.wake.retry * 4).await
    }

    fn played(&self) -> Option<PlayedStream> {
        self.stream.lock().expect("stream lock").clone()
    }

    /// Whether the renderer still has the stream we started, not a track another app sent
    /// since (a Qobuz Connect bridge). Unknown counts as ours: live radio needs a stop.
    async fn plays_our_stream(&self) -> bool {
        let Some(played) = self.played() else {
            return false;
        };
        match self.soap("GetPositionInfo", "").await {
            Ok(position) => is_our_stream(&played, &position),
            Err(e) => {
                debug!(error = %e, "kef upnp position failed");
                true
            }
        }
    }

    /// Status of what plays on the Wi-Fi input (UPnP). A failed lookup shows nothing playing
    /// rather than failing the whole poll: the control API already answered.
    async fn wifi_status(&self, status: &mut SpeakerStatus) {
        let (state, position) =
            tokio::join!(self.transport_state(), self.soap("GetPositionInfo", ""));
        let state = match state {
            Ok(state) => state,
            Err(e) => {
                debug!(error = %e, "kef upnp status failed");
                return;
            }
        };
        let position = position.unwrap_or_default();
        let ours = self
            .played()
            .filter(|played| is_our_stream(played, &position));
        status.mode = transport_mode(&state, ours.is_some());
        status.position_s = xml_field(&position, "RelTime")
            .and_then(|t| hms_seconds(&t))
            .unwrap_or(0);
        if status.mode.is_none() {
            return;
        }
        match ours {
            Some(played) => {
                status.title = played.title.clone();
                status.station_name = played.title.clone();
                status.cover_url = played.cover_url.clone();
                status.live = true;
                status.quality = played.quality.clone();
                status.position_s = 0;
                status.station = Some(std::sync::Arc::new(played.station()));
            }
            None => foreign_track(&position, status),
        }
    }
}

/// The renderer's track (`GetPositionInfo`) is `played`: the title we sent with it.
fn is_our_stream(played: &PlayedStream, position: &str) -> bool {
    let title = xml_field(position, "TrackMetaData")
        .and_then(|meta| xml_field(&meta, "dc:title"))
        .unwrap_or_default();
    !title.is_empty() && played.title == title
}

/// What another app plays on the Wi-Fi input over UPnP (e.g. a Qobuz Connect bridge such as
/// qobuz-proxy): the LSX echoes the DIDL sent with the stream in `GetPositionInfo`.
fn foreign_track(position: &str, status: &mut SpeakerStatus) {
    let meta = xml_field(position, "TrackMetaData").unwrap_or_default();
    let field = |tag: &str| xml_field(&meta, tag).unwrap_or_default();
    status.title = field("dc:title");
    status.artist = xml_field(&meta, "upnp:artist")
        .or_else(|| xml_field(&meta, "dc:creator"))
        .unwrap_or_default();
    status.album = field("upnp:album");
    status.cover_url = field("upnp:albumArtURI");
    status.duration_s = xml_field(position, "TrackDuration")
        .and_then(|t| hms_seconds(&t))
        .and_then(|s| u32::try_from(s).ok())
        .unwrap_or(0);
    status.quality = didl_quality(&meta);
}

/// Quality from the DIDL `<res>` of a track: its content type, `sampleFrequency`,
/// `bitsPerSample` and `bitrate` (bytes per second, as UPnP defines it).
fn didl_quality(meta: &str) -> Option<StreamQuality> {
    let res = meta.split_once("<res ")?.1.split_once('>')?.0;
    let attr = |name: &str| {
        let value = res.split_once(&format!("{name}=\""))?.1;
        value.split_once('"').map(|(value, _)| value)
    };
    let number = |name: &str| attr(name).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let content_type = attr("protocolInfo")?.split(':').nth(2)?;
    StreamQuality::from_codec(
        content_type,
        number("bitrate").saturating_mul(8) / 1000,
        number("sampleFrequency"),
        number("bitsPerSample"),
    )
}

#[async_trait]
impl SpeakerBackend for KefLegacy {
    async fn status(&self) -> Result<SpeakerStatus> {
        let (source, volume) = self.read_source_and_volume().await?;
        let mut status = SpeakerStatus {
            power: if is_on(source) {
                SpeakerPower::On
            } else {
                SpeakerPower::Standby
            },
            volume: volume & !MUTE_BIT,
            muted: volume & MUTE_BIT != 0,
            source: input_name(input_code(source)).to_string(),
            ..Default::default()
        };
        if status.power == SpeakerPower::On && input_code(source) == INPUT_WIFI {
            self.wifi_status(&mut status).await;
        }
        Ok(status)
    }

    async fn play(&self) -> Result<()> {
        let state = self.transport_state().await.unwrap_or_default();
        match (state.as_str(), self.played()) {
            // Nothing loaded (after standby): start the last stream again.
            ("NO_MEDIA_PRESENT" | "", Some(played)) => self.play_stream(&played).await,
            _ => self.soap("Play", "<Speed>1</Speed>").await.map(|_| ()),
        }
    }

    async fn pause(&self) -> Result<()> {
        // Live radio has no pause on this speaker (HTTP 500): stop it, play restarts it.
        if self.plays_our_stream().await {
            return self.soap("Stop", "").await.map(|_| ());
        }
        // A track another app sent (a Qobuz Connect bridge) pauses, so play resumes it where
        // it was: a stop would drop it, and play would start it over.
        if let Err(e) = self.soap("Pause", "").await {
            // Another app's live stream cannot pause either.
            warn!(error = %e, "kef pause refused; stopping instead");
            return self.soap("Stop", "").await.map(|_| ());
        }
        Ok(())
    }

    async fn set_volume(&self, level: u8) -> Result<()> {
        // A level is always unmuted: Loxone shows a muted speaker as volume 0.
        self.write_register(REG_VOLUME, level.min(100)).await
    }

    async fn power(&self, on: bool) -> Result<()> {
        let source = self.read_register(REG_SOURCE).await?;
        if !on {
            // Switched off: a stream kept from before must not restart on the next play.
            *self.stream.lock().expect("stream lock") = None;
        }
        self.write_register(REG_SOURCE, source_byte(source, input_code(source), on))
            .await
    }

    /// Play a radio station from its Loxone audiopath (`{"audiopath": …}`), resolved to a
    /// fresh stream URL.
    async fn play_station(&self, media: &Value) -> Result<()> {
        let audiopath = media
            .get("audiopath")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("station without audiopath"))?;
        let resolved = crate::radio::resolve_radio_audiopath(audiopath).await?;
        let title = if resolved.title.is_empty() {
            audiopath.to_string()
        } else {
            resolved.title
        };
        let (url, content_type) = fetch_target(
            &self.http,
            &resolved.stream_url,
            resolved.content_type,
            stream_relay(),
            RelayPolicy::WhenNeeded,
        )
        .await;
        self.play_stream(&PlayedStream {
            audiopath: audiopath.to_string(),
            title,
            cover_url: resolved.cover_url.unwrap_or_default(),
            url,
            quality: stream_quality(resolved.quality, &content_type),
            content_type,
        })
        .await
    }

    /// Waking takes about 10 s, then the play may need a few tries.
    fn command_timeout(&self) -> Option<Duration> {
        Some(self.wake.timeout * 2 + UPNP_TIMEOUT * 4)
    }
}

/// Value of a read reply `[0x52, register, 0x81, value, checksum]`.
fn register_value(register: u8, reply: &[u8]) -> Option<u8> {
    reply
        .windows(4)
        .find(|w| w[0] == 0x52 && w[1] == register && w[2] == 0x81)
        .map(|w| w[3])
}

fn is_on(source: u8) -> bool {
    source & OFF_BIT == 0
}

fn input_code(source: u8) -> u8 {
    match source & 0x0f {
        // aiokef: 48 (timer bits only) reads as Wi-Fi on both models.
        0 => INPUT_WIFI,
        code => code,
    }
}

/// Source byte for `input`, keeping the standby timer and orientation of `current`.
fn source_byte(current: u8, input: u8, on: bool) -> u8 {
    (current & KEEP_BITS) | (input & 0x0f) | if on { 0 } else { OFF_BIT }
}

/// Source id for the vendor-neutral mapper ([`super::map`]).
fn input_name(code: u8) -> &'static str {
    match code {
        INPUT_WIFI => "wifi",
        9 | 15 => "bluetooth",
        10 => "aux",
        11 => "optical",
        12 => "usb",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player_state::Mode;
    use serde_json::json;

    #[test]
    fn source_byte_keeps_timer_and_orientation() {
        // LSX on Wi-Fi, R/L, 20 min timer (probe 2026-12-05).
        assert!(is_on(0x42));
        assert_eq!(input_code(0x42), INPUT_WIFI);
        assert!(!is_on(0xc2));
        assert_eq!(source_byte(0x42, INPUT_WIFI, false), 0xc2);
        assert_eq!(source_byte(0xc2, INPUT_WIFI, true), 0x42);
        // Optical with the 60 min timer, woken into Wi-Fi.
        assert_eq!(source_byte(0x1b | OFF_BIT, INPUT_WIFI, true), 0x12);
        assert_eq!(input_code(0x30), INPUT_WIFI, "aiokef: 48 is Wi-Fi");
        assert_eq!(input_name(11), "optical");
        assert_eq!(input_name(15), "bluetooth");
    }

    #[test]
    fn register_values_come_from_the_matching_reply() {
        assert_eq!(
            register_value(REG_SOURCE, &[0x52, 0x30, 0x81, 0x42, 0x5b]),
            Some(0x42)
        );
        assert_eq!(
            register_value(REG_VOLUME, &[0x52, 0x25, 0x81, 0x2c, 0x34]),
            Some(44)
        );
        assert_eq!(
            register_value(REG_VOLUME, &[0x52, 0x30, 0x81, 0x42, 0x5b]),
            None
        );
        assert_eq!(register_value(REG_SOURCE, &[0x52, 0x11, 0xff]), None);
    }

    /// Local stand-ins for both APIs: a TCP control server holding a source and volume byte,
    /// and an HTTP AVTransport that records actions.
    mod fake {
        use super::*;
        use axum::{extract::State, http::HeaderMap, routing::post, Router};
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        #[derive(Clone, Default)]
        pub struct Speaker {
            pub source: Arc<Mutex<u8>>,
            pub volume: Arc<Mutex<u8>>,
            /// Reads of the source register before a written "on" shows (waking).
            pub wake_reads: Arc<Mutex<u32>>,
            pub pending_source: Arc<Mutex<Option<u8>>>,
            pub actions: Arc<Mutex<Vec<String>>>,
            pub transport: Arc<Mutex<String>>,
            pub title: Arc<Mutex<String>>,
            /// Pause on live radio answers HTTP 500, as on the LSX.
            pub refuse_pause: bool,
        }

        pub async fn serve(speaker: Speaker) -> KefLegacy {
            let control = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let control_addr = control.local_addr().unwrap().to_string();
            let s = speaker.clone();
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = control.accept().await else {
                        return;
                    };
                    let s = s.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 16];
                        while let Ok(n) = socket.read(&mut buf).await {
                            if n == 0 {
                                return;
                            }
                            let reply = s.control(&buf[..n]);
                            if socket.write_all(&reply).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            let upnp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upnp_base = format!("http://{}", upnp.local_addr().unwrap());
            let app = Router::new()
                .route("/AVTransport/ctrl", post(av_transport))
                .with_state(speaker);
            tokio::spawn(async move { axum::serve(upnp, app).await.unwrap() });
            let mut backend = KefLegacy::with_endpoints(control_addr, upnp_base);
            backend.wake = WakeTiming {
                timeout: Duration::from_millis(500),
                retry: Duration::from_millis(10),
            };
            backend
        }

        impl Speaker {
            fn control(&self, message: &[u8]) -> Vec<u8> {
                match message {
                    [0x47, REG_SOURCE, 0x80] => {
                        let mut reads = self.wake_reads.lock().unwrap();
                        if *reads > 0 {
                            *reads -= 1;
                        } else if let Some(next) = self.pending_source.lock().unwrap().take() {
                            *self.source.lock().unwrap() = next;
                        }
                        vec![0x52, REG_SOURCE, 0x81, *self.source.lock().unwrap(), 0]
                    }
                    [0x47, REG_VOLUME, 0x80] => {
                        vec![0x52, REG_VOLUME, 0x81, *self.volume.lock().unwrap(), 0]
                    }
                    [0x53, REG_SOURCE, 0x81, value] => {
                        if *self.wake_reads.lock().unwrap() > 0 {
                            *self.pending_source.lock().unwrap() = Some(*value);
                        } else {
                            *self.source.lock().unwrap() = *value;
                        }
                        self.actions
                            .lock()
                            .unwrap()
                            .push(format!("source {value:#04x}"));
                        vec![0x52, 0x11, 0xff]
                    }
                    [0x53, REG_VOLUME, 0x81, value] => {
                        *self.volume.lock().unwrap() = *value;
                        vec![0x52, 0x11, 0xff]
                    }
                    _ => vec![0x52, 0x00],
                }
            }
        }

        async fn av_transport(
            State(s): State<Speaker>,
            headers: HeaderMap,
            body: String,
        ) -> (axum::http::StatusCode, String) {
            let action = headers
                .get("SOAPACTION")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim_matches('"').split('#').nth(1))
                .unwrap_or_default()
                .to_string();
            let ok = |inner: String| (axum::http::StatusCode::OK, inner);
            match action.as_str() {
                "GetTransportInfo" => ok(format!(
                    "<CurrentTransportState>{}</CurrentTransportState>",
                    s.transport.lock().unwrap()
                )),
                "GetPositionInfo" => {
                    let title = s.title.lock().unwrap().clone();
                    let meta = if title.is_empty() {
                        String::new()
                    } else {
                        xml_escape(&format!(
                            "<DIDL-Lite><item><dc:title>{}</dc:title></item></DIDL-Lite>",
                            xml_escape(&title)
                        ))
                    };
                    ok(format!(
                        "<TrackMetaData>{meta}</TrackMetaData><RelTime>0:00:07</RelTime>"
                    ))
                }
                _ => {
                    s.actions.lock().unwrap().push(action.clone());
                    match action.as_str() {
                        "SetAVTransportURI" => {
                            let meta = xml_field(&body, "CurrentURIMetaData").unwrap_or_default();
                            *s.title.lock().unwrap() =
                                xml_field(&meta, "dc:title").unwrap_or_default();
                            *s.transport.lock().unwrap() = "STOPPED".into();
                        }
                        "Play" => *s.transport.lock().unwrap() = "PLAYING".into(),
                        "Stop" => *s.transport.lock().unwrap() = "STOPPED".into(),
                        "Pause" if s.refuse_pause => {
                            return (
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                "<errorDescription>Action Failed</errorDescription>".into(),
                            )
                        }
                        "Pause" => *s.transport.lock().unwrap() = "PAUSED_PLAYBACK".into(),
                        _ => {}
                    }
                    ok(String::new())
                }
            }
        }
    }

    fn station() -> Value {
        json!({"audiopath": "http://example.org/radio2.mp3"})
    }

    #[tokio::test]
    async fn a_station_wakes_the_speaker_into_wifi_then_plays() {
        // Asleep on optical with the 60 min timer; the wake shows after two reads.
        let speaker = fake::Speaker {
            source: Arc::new(Mutex::new(0x1b | OFF_BIT)),
            wake_reads: Arc::new(Mutex::new(2)),
            transport: Arc::new(Mutex::new("NO_MEDIA_PRESENT".into())),
            refuse_pause: true,
            ..Default::default()
        };
        let backend = fake::serve(speaker.clone()).await;
        assert_eq!(backend.status().await.unwrap().power, SpeakerPower::Standby);

        backend.play_station(&station()).await.unwrap();
        assert_eq!(
            speaker.actions.lock().unwrap().clone(),
            ["source 0x12", "SetAVTransportURI", "Play"]
        );

        let status = backend.status().await.unwrap();
        assert_eq!(status.power, SpeakerPower::On);
        assert_eq!(status.source, "wifi");
        assert_eq!(status.mode, Some(Mode::Play));
        assert!(status.live);
        let replay = status.station.expect("replayable station");
        assert_eq!(replay.audiopath, "http://example.org/radio2.mp3");
        assert_eq!(replay.media, station());

        // Pause stops live radio (Pause is refused); it still shows, as paused.
        backend.pause().await.unwrap();
        assert_eq!(speaker.actions.lock().unwrap().last().unwrap(), "Stop");
        assert_eq!(backend.status().await.unwrap().mode, Some(Mode::Pause));
        backend.play().await.unwrap();
        assert_eq!(speaker.actions.lock().unwrap().last().unwrap(), "Play");
    }

    #[tokio::test]
    async fn play_after_standby_replays_the_last_stream() {
        let speaker = fake::Speaker {
            source: Arc::new(Mutex::new(0x42)),
            transport: Arc::new(Mutex::new("NO_MEDIA_PRESENT".into())),
            ..Default::default()
        };
        let backend = fake::serve(speaker.clone()).await;
        backend.play_station(&station()).await.unwrap();
        // Standby clears the speaker's transport, not our memory of the stream.
        *speaker.transport.lock().unwrap() = "NO_MEDIA_PRESENT".into();
        speaker.actions.lock().unwrap().clear();
        backend.play().await.unwrap();
        assert_eq!(
            speaker.actions.lock().unwrap().clone(),
            ["SetAVTransportURI", "Play"]
        );
    }

    #[tokio::test]
    async fn other_inputs_volume_mute_and_power() {
        let speaker = fake::Speaker {
            source: Arc::new(Mutex::new(0x4b)),
            volume: Arc::new(Mutex::new(30 | MUTE_BIT)),
            ..Default::default()
        };
        let backend = fake::serve(speaker.clone()).await;
        let status = backend.status().await.unwrap();
        assert_eq!(status.source, "optical");
        assert!(status.muted);
        assert_eq!(status.volume, 30);
        assert!(status.mode.is_none(), "no UPnP lookup off Wi-Fi");

        backend.set_volume(45).await.unwrap();
        assert_eq!(*speaker.volume.lock().unwrap(), 45, "a level unmutes");
        backend.power(false).await.unwrap();
        assert_eq!(
            *speaker.source.lock().unwrap(),
            0xcb,
            "optical, off, R/L kept"
        );
        backend.power(true).await.unwrap();
        assert_eq!(*speaker.source.lock().unwrap(), 0x4b);
    }

    #[tokio::test]
    async fn something_else_playing_shows_its_own_title() {
        let speaker = fake::Speaker {
            source: Arc::new(Mutex::new(0x02)),
            transport: Arc::new(Mutex::new("PLAYING".into())),
            title: Arc::new(Mutex::new("Album track".into())),
            ..Default::default()
        };
        let backend = fake::serve(speaker).await;
        let status = backend.status().await.unwrap();
        assert_eq!(status.mode, Some(Mode::Play));
        assert_eq!(status.title, "Album track");
        assert!(!status.live && status.station.is_none());
        assert_eq!(status.position_s, 7);
    }

    #[tokio::test]
    async fn a_track_another_app_sent_pauses_and_resumes() {
        let speaker = fake::Speaker {
            source: Arc::new(Mutex::new(0x02)),
            transport: Arc::new(Mutex::new("NO_MEDIA_PRESENT".into())),
            ..Default::default()
        };
        let backend = fake::serve(speaker.clone()).await;
        // Our radio played earlier; then a Qobuz Connect bridge sent a track.
        backend.play_station(&station()).await.unwrap();
        *speaker.title.lock().unwrap() = "La Loquilla".into();
        speaker.actions.lock().unwrap().clear();

        backend.pause().await.unwrap();
        assert_eq!(speaker.actions.lock().unwrap().clone(), ["Pause"]);
        let status = backend.status().await.unwrap();
        assert_eq!(status.mode, Some(Mode::Pause));
        assert_eq!(status.title, "La Loquilla");
        backend.play().await.unwrap();
        assert_eq!(speaker.actions.lock().unwrap().clone(), ["Pause", "Play"]);
        assert_eq!(backend.status().await.unwrap().mode, Some(Mode::Play));
    }

    #[tokio::test]
    async fn a_stream_another_app_sent_that_cannot_pause_is_stopped() {
        let speaker = fake::Speaker {
            source: Arc::new(Mutex::new(0x02)),
            transport: Arc::new(Mutex::new("PLAYING".into())),
            title: Arc::new(Mutex::new("Someone's radio".into())),
            refuse_pause: true,
            ..Default::default()
        };
        let backend = fake::serve(speaker.clone()).await;
        backend.pause().await.unwrap();
        assert_eq!(speaker.actions.lock().unwrap().clone(), ["Pause", "Stop"]);
    }

    #[test]
    fn a_track_another_app_plays_shows_its_metadata() {
        // A Qobuz track sent by qobuz-proxy (KEF LSX, 2026-12-13).
        let body = include_str!("../../tests/fixtures/speakers/lsx_upnp_position_qobuz_proxy.xml");
        let mut status = SpeakerStatus::default();
        foreign_track(body, &mut status);
        assert_eq!(status.title, "La Loquilla");
        assert_eq!(status.artist, "Natalia Auli");
        assert_eq!(status.album, "Sincretismo");
        assert_eq!(
            status.cover_url,
            "https://static.qobuz.com/images/covers/ix/xf/l600v9d6axfix_600.jpg"
        );
        assert_eq!(status.duration_s, 433);
        let quality = status.quality.expect("quality").text();
        assert_eq!(
            (quality.label.as_str(), quality.detail.as_str()),
            ("Hi-Res FLAC", "24-bit, 96 kHz")
        );

        // Only a title (the fake below, or a bare DIDL): the rest stays empty.
        let mut status = SpeakerStatus::default();
        foreign_track(
            "<TrackMetaData>&lt;dc:creator&gt;Someone&lt;/dc:creator&gt;</TrackMetaData>",
            &mut status,
        );
        assert_eq!(status.artist, "Someone");
        assert_eq!((status.duration_s, status.cover_url.as_str()), (0, ""));
    }

    #[tokio::test]
    async fn an_unreachable_control_port_fails_the_poll() {
        let backend = KefLegacy::with_endpoints("127.0.0.1:9".into(), "http://127.0.0.1:9".into());
        assert!(backend.status().await.is_err());
    }

    use std::sync::{Arc, Mutex};

    /// Times volume steps on a real LSX, each followed by a status poll as after a Loxone
    /// volume press. Writes the level it already has, so nothing is heard:
    /// `KEF_LEGACY_LIVE=<ip> cargo test live_kef_legacy_volume_timing -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a real KEF LSX on the LAN"]
    async fn live_kef_legacy_volume_timing() {
        let host = std::env::var("KEF_LEGACY_LIVE").expect("KEF_LEGACY_LIVE=<ip>");
        let backend = KefLegacy::new(&host);
        let level = backend.status().await.unwrap().volume;
        let started = Instant::now();
        for _ in 0..5 {
            let step = Instant::now();
            backend.set_volume(level).await.unwrap();
            backend.status().await.unwrap();
            println!("step + poll: {:.2}s", step.elapsed().as_secs_f32());
        }
        println!(
            "5 steps: {:.2}s (level {level})",
            started.elapsed().as_secs_f32()
        );
    }

    /// Plays on a real LSX (wakes it): `KEF_LEGACY_LIVE=<ip> KEF_LEGACY_STREAM=<url> cargo test
    /// live_kef_legacy -- --ignored --nocapture`. With `KEF_LEGACY_RELAY=http://<host>:7091`
    /// (a running audioserver) HTTPS and Ogg FLAC streams go through its relay.
    #[tokio::test]
    #[ignore = "needs a real KEF LSX on the LAN; starts playback"]
    async fn live_kef_legacy() {
        if let Ok(relay) = std::env::var("KEF_LEGACY_RELAY") {
            crate::upnp::stream::set_stream_relay(&relay);
        }
        let host = std::env::var("KEF_LEGACY_LIVE").expect("KEF_LEGACY_LIVE=<ip>");
        let backend = KefLegacy::new(&host);
        let started = Instant::now();
        let at = || started.elapsed().as_secs_f32();
        println!("{:>5.1}s {:?}", at(), backend.status().await);
        if let Ok(url) = std::env::var("KEF_LEGACY_STREAM") {
            let played = backend.play_station(&json!({ "audiopath": url })).await;
            println!("{:>5.1}s play_station: {played:?}", at());
            for _ in 0..6 {
                let s = backend.status().await.unwrap();
                println!(
                    "{:>5.1}s {:?} {:?} {:?} {}",
                    at(),
                    s.power,
                    s.mode,
                    s.title,
                    s.volume
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            println!("{:>5.1}s pause: {:?}", at(), backend.pause().await);
            println!(
                "{:>5.1}s {:?}",
                at(),
                backend.status().await.map(|s| s.mode)
            );
        }
    }
}
