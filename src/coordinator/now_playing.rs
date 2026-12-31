//! What a zone plays, as the admin page shows it: the zone's wire state (title, cover through
//! our relay) with the source and stream quality its speaker reports.

use serde::Serialize;

use crate::{
    player_state::{Mode, PlayerState},
    speaker::{map::source_label, quality::QualityText, SpeakerStatus},
    zone_enrich::IMGCACHE_RELAY_PATH,
};

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct NowPlaying {
    playing: bool,
    title: String,
    artist: String,
    album: String,
    /// Path of the cover on the page's own origin; empty without a cover.
    cover: String,
    /// Where it comes from: "Qobuz", "TuneIn", "AirPlay", …
    source: String,
    /// No track length (radio, a line input).
    live: bool,
    position_s: i64,
    duration_s: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    quality: Option<QualityText>,
}

impl NowPlaying {
    /// `speaker` is the zone's speaker unless something else plays there (Cast radio). `None`
    /// while nothing plays.
    pub(crate) fn new(state: &PlayerState, speaker: Option<&SpeakerStatus>) -> Option<Self> {
        if state.mode == Mode::Stop {
            return None;
        }
        let on_air = !state.station.is_empty();
        let title = [&state.title, &state.station]
            .into_iter()
            .find(|t| !t.is_empty())
            .cloned()
            .unwrap_or_default();
        // Radio that tells the song: the station goes where a track's artist is.
        let artist = if on_air && state.artist.is_empty() && state.station != title {
            state.station.clone()
        } else {
            state.artist.clone()
        };
        Some(Self {
            playing: state.mode == Mode::Play,
            title,
            artist,
            album: state.album.clone(),
            cover: cover_path(&state.cover_url),
            source: source_name(&state.audiopath, speaker),
            live: state.duration == 0,
            position_s: state.time,
            duration_s: state.duration,
            quality: speaker
                .and_then(|s| s.quality.as_ref())
                .map(|quality| quality.text()),
        })
    }
}

fn source_name(audiopath: &str, speaker: Option<&SpeakerStatus>) -> String {
    if audiopath.starts_with("tunein:") {
        return "TuneIn".into();
    }
    if crate::radio::is_radio_audiopath(audiopath) {
        return "a custom stream".into();
    }
    match speaker.map(|s| s.source.as_str()).unwrap_or_default() {
        "upnp" => "UPnP".into(),
        "wifi" => String::new(),
        "radio" => "internet radio".into(),
        "cast" => "Google Cast".into(),
        source => source_label(source),
    }
}

/// A cover URL of our relay as a path on the admin page's own origin, where the relay is
/// served too on every port (at [`IMGCACHE_RELAY_PATH`]): it loads over HTTP and HTTPS, by
/// any address the page was opened with. Another URL stays as it is.
fn cover_path(url: &str) -> String {
    let Some((_, query)) = url.split_once("/cors-proxy?") else {
        return url.to_string();
    };
    format!("{IMGCACHE_RELAY_PATH}?{query}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{player_state::Playerid, speaker::StreamQuality};

    fn state(mode: Mode, title: &str) -> PlayerState {
        PlayerState {
            mode,
            title: title.into(),
            ..PlayerState::idle(Playerid(1))
        }
    }

    #[test]
    fn a_track_shows_its_cover_source_and_quality() {
        let mut track = state(Mode::Play, "Sunrise");
        track.artist = "Norah Jones".into();
        track.audiopath = "qobuz:track:1".into();
        track.duration = 220;
        track.time = 93;
        track.cover_url =
            "http://10.0.0.2:7091/cors-proxy?url=https%3A%2F%2Fc%2F1.jpg&sig=x".into();
        let speaker = SpeakerStatus {
            source: "qobuz".into(),
            quality: StreamQuality::from_codec("flac", 0, 96_000, 24),
            ..Default::default()
        };
        let now = NowPlaying::new(&track, Some(&speaker)).unwrap();
        assert!(now.playing && !now.live);
        assert_eq!(now.source, "Qobuz");
        assert_eq!((now.position_s, now.duration_s), (93, 220));
        assert_eq!(
            now.cover,
            "/imgcache/cors-proxy?url=https%3A%2F%2Fc%2F1.jpg&sig=x"
        );
        assert_eq!(now.quality.unwrap().label, "Hi-Res FLAC");
    }

    #[test]
    fn radio_shows_the_station_once_and_beside_a_song() {
        let mut radio = state(Mode::Pause, "Radio Paradise");
        radio.station = "Radio Paradise".into();
        radio.audiopath = "tunein:station:s1".into();
        let now = NowPlaying::new(&radio, None).unwrap();
        assert!(now.live && !now.playing);
        assert_eq!((now.artist.as_str(), now.source.as_str()), ("", "TuneIn"));

        radio.title = "The The - Dogs of Lust".into();
        let now = NowPlaying::new(&radio, None).unwrap();
        assert_eq!(now.artist, "Radio Paradise");

        radio.title.clear();
        let now = NowPlaying::new(&radio, None).unwrap();
        assert_eq!(
            (now.title.as_str(), now.artist.as_str()),
            ("Radio Paradise", "")
        );
    }

    #[test]
    fn sources_have_readable_names() {
        let named = |audiopath: &str, source: &str| {
            let status = SpeakerStatus {
                source: source.into(),
                ..Default::default()
            };
            source_name(audiopath, Some(&status))
        };
        assert_eq!(named("custom:station:1", "upnp"), "a custom stream");
        assert_eq!(named("", "upnp"), "UPnP");
        assert_eq!(named("", "airplay"), "AirPlay");
        assert_eq!(named("", "wifi"), "");
        assert_eq!(named("speaker:radio:1", "radio"), "internet radio");
    }

    #[test]
    fn nothing_playing_and_foreign_covers() {
        assert_eq!(NowPlaying::new(&state(Mode::Stop, "x"), None), None);
        assert_eq!(cover_path("http://10.0.0.9/c.jpg"), "http://10.0.0.9/c.jpg");
        assert_eq!(cover_path(""), "");
    }
}
