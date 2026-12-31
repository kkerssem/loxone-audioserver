//! Speaker control backends: per-zone play/pause, volume, power and now-playing from a
//! speaker's own LAN API. Content is started in the speaker's app; Loxone controls and mirrors it.
//!
//! Vendor implementations plug in through [`connect_backend`]; the vendor-neutral pieces are the
//! [`SpeakerBackend`] trait, the [`map`] status mapper, mDNS [`discovery`], zone [`binding`] and the
//! polling [`manager`].

pub mod beo;
pub mod binding;
pub mod discovery;
pub mod kef_auth;
pub mod kef_legacy;
pub mod manager;
pub mod map;
pub mod product;
pub mod quality;
pub mod stream800;

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::player_state::Mode;

pub use discovery::DiscoveredSpeaker;
pub use manager::{SpeakerEvent, SpeakerManager};
pub use quality::StreamQuality;

/// Which local API a speaker speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpeakerKind {
    /// KEF W2 platform on StreamUnlimited (LS60, LSX II, LS50 Wireless II): HTTP `getData`/`setData`.
    KefStream800,
    /// Naim on StreamUnlimited (Mu-so Qb 2nd gen): same HTTP `getData`, Naim power API on 15081.
    NaimStream800,
    /// KEF LSX / LS50 Wireless first generation: binary TCP protocol on port 50001.
    KefLegacy,
    /// Bang & Olufsen BeoLink / ASE (Beoplay M3, A6, M5, …): BeoNetRemote HTTP API on 8080.
    Beo,
}

impl std::str::FromStr for SpeakerKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "kef_stream800" => Ok(Self::KefStream800),
            "naim_stream800" => Ok(Self::NaimStream800),
            "kef_legacy" => Ok(Self::KefLegacy),
            "beo" => Ok(Self::Beo),
            other => anyhow::bail!("unknown speaker_kind {other:?}"),
        }
    }
}

impl SpeakerKind {
    /// Whether Qobuz can be browsed through the speaker's own login: a Naim through its
    /// `qobuz:/…` folders (`getRows qobuz:`; Mu-so Qb 2), a KEF through the same folders
    /// under its airable service (LS60, 2026-12-05).
    pub fn browses_qobuz(self) -> bool {
        matches!(self, Self::NaimStream800 | Self::KefStream800)
    }

    /// Whether the speaker plays Qobuz items from its own login: a Naim from `qobuz:/…`, a KEF
    /// from the same item under its airable service (LS60, 2026-12-05).
    pub fn plays_qobuz(self) -> bool {
        matches!(self, Self::NaimStream800 | Self::KefStream800)
    }

    /// Whether the backend has next / previous track (Naim `/nowplaying?cmd=next|prev`, KEF
    /// `player:player/control` `next` / `previous`).
    pub fn can_skip(self) -> bool {
        matches!(self, Self::NaimStream800 | Self::KefStream800)
    }

    /// Whether the backend sets repeat and shuffle (StreamUnlimited `playMode`; a KEF with
    /// firmware 3.0 only over its authenticated API, see [`kef_auth`]).
    pub fn sets_play_mode(self) -> bool {
        matches!(self, Self::NaimStream800 | Self::KefStream800)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::KefStream800 => "kef_stream800",
            Self::NaimStream800 => "naim_stream800",
            Self::KefLegacy => "kef_legacy",
            Self::Beo => "beo",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SpeakerPower {
    #[default]
    On,
    Standby,
    /// The speaker did not answer (switched off at the wall, Wi-Fi asleep, wrong address).
    Unreachable,
}

/// One poll of a speaker, in vendor-neutral terms.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SpeakerStatus {
    pub power: SpeakerPower,
    /// `None` when the speaker is on but reports nothing playing.
    pub mode: Option<Mode>,
    /// 0–100.
    pub volume: u8,
    pub muted: bool,
    /// Lowercase source id: `"wifi"`, `"airplay"`, `"spotify"`, `"bluetooth"`, `"optical"`, …
    pub source: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover_url: String,
    pub duration_s: u32,
    pub position_s: i64,
    /// Live stream (internet radio): there is no track length.
    pub live: bool,
    /// Name of the live station (StreamUnlimited `mediaRoles.title`), while `title` may be the
    /// song it plays now (`"Artist - Song"`); `""` if unknown.
    pub station_name: String,
    /// Opaque id of the current play session, new when a stream (re)starts; `""` if unknown.
    /// Lets the Loxone App reload a cover whose URL did not change (see
    /// [`crate::zone_enrich::apply_cover_proxy`]).
    pub play_session: String,
    /// Live radio started from the speaker's own app that the speaker can play again from a
    /// description (a room favorite); `None` for anything else.
    pub station: Option<Arc<SpeakerStation>>,
    /// The speaker's own path of the track that plays (StreamUnlimited `trackRoles.path`, e.g.
    /// `qobuz:/track?id=…`); `""` if it has none.
    pub track_path: String,
    /// The Qobuz album or playlist the track plays from (StreamUnlimited `mediaRoles.path` while
    /// it names one, e.g. `qobuz:/playlist?id=…`): its rows are the zone's queue. `""` for
    /// anything else (a single track, Qobuz Connect, radio).
    pub list_path: String,
    /// Repeat and shuffle; `None` when the speaker has none or did not say.
    pub play_mode: Option<PlayMode>,
    /// Codec, bitrate and sample rate of what plays, as far as known.
    pub quality: Option<StreamQuality>,
}

/// Repeat and shuffle of what the speaker plays (StreamUnlimited
/// `settings:/mediaPlayer/playMode`, one setting for both).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlayMode {
    pub repeat: RepeatMode,
    pub shuffle: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RepeatMode {
    #[default]
    Off,
    /// The whole album or playlist.
    All,
    /// The track.
    One,
}

/// One page of a folder in a music service the speaker is logged into.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServiceRows {
    /// Items in the whole folder.
    pub total: usize,
    /// The speaker's rows for the page (StreamUnlimited `getRows`).
    pub rows: Vec<serde_json::Value>,
}

/// A radio station as the speaker describes it, enough to play it again on that speaker.
#[derive(Clone, PartialEq)]
pub struct SpeakerStation {
    /// Stable audiopath for the Loxone App (`speaker:radio:<crc32 of the speaker's path>`).
    pub audiopath: String,
    /// The speaker's own description (StreamUnlimited `mediaRoles`), sent back to play it.
    pub media: serde_json::Value,
}

impl std::fmt::Debug for SpeakerStation {
    // The description holds stream URLs and is long: only the audiopath goes into logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SpeakerStation")
            .field(&self.audiopath)
            .finish()
    }
}

/// Audiopath prefix of stations described by the speaker (see [`SpeakerStation`]).
pub const STATION_AUDIOPATH_PREFIX: &str = "speaker:radio:";

impl SpeakerStatus {
    pub fn unreachable() -> Self {
        Self {
            power: SpeakerPower::Unreachable,
            ..Default::default()
        }
    }

    pub fn is_playing(&self) -> bool {
        self.power == SpeakerPower::On && matches!(self.mode, Some(Mode::Play))
    }
}

/// A command Loxone sends to a speaker.
#[derive(Clone, Debug, PartialEq)]
pub enum SpeakerCommand {
    Play,
    Pause,
    SetVolume(u8),
    Power(bool),
    /// Jump to this many seconds into the current track.
    Seek(u32),
    /// Play a station the speaker described earlier (a room favorite's `mediaRoles`).
    PlayStation(Arc<serde_json::Value>),
    /// Play an item of a music service the speaker is logged into (its `mediaRoles`).
    PlayItem(Arc<serde_json::Value>),
    /// Play an album or playlist (its `mediaRoles`) from a track in it.
    PlayItemFrom(Arc<serde_json::Value>, crate::qobuz::StartTrack),
    /// Next (`true`) or previous track.
    Skip(bool),
    /// Repeat and shuffle.
    SetPlayMode(PlayMode),
}

impl SpeakerCommand {
    /// The Loxone radio audiopath of a station played from it (`PlayStation({"audiopath"})`).
    pub fn radio_audiopath(&self) -> Option<&str> {
        match self {
            Self::PlayStation(media) => radio_audiopath(media),
            _ => None,
        }
    }
}

/// The Loxone radio audiopath in a station description (`{"audiopath": …}`): what the
/// audioserver resolves and plays through the speaker's UPnP renderer, as opposed to the
/// speaker's own station description (StreamUnlimited `mediaRoles`).
pub fn radio_audiopath(media: &serde_json::Value) -> Option<&str> {
    media.get("audiopath").and_then(serde_json::Value::as_str)
}

/// The airable radio station in a station description: a KEF's airable path
/// (`airable:https://<n>.airable.io/id/airable/radio/<id>`), B&O Radio's `stationId`, or
/// [`airable_station_media`]. B&O Radio is airable: the same station has the same id on both
/// (LS60 and Beoplay M3, 2026-12-13), so a favorite of one plays on the other.
pub fn airable_radio_id(media: &serde_json::Value) -> Option<&str> {
    let id = match media
        .pointer("/beoradio/stationId")
        .or_else(|| media.pointer("/airable/radioId"))
    {
        Some(id) => id.as_str()?,
        None => {
            let path = media.get("path")?.as_str()?;
            path.strip_prefix("airable:https://")?
                .split_once("/id/airable/radio/")?
                .1
        }
    };
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then_some(id)
}

/// `speaker_kind` of a station found by an airable radio search rather than saved from a
/// speaker: it plays on any speaker that [`plays_airable_radio`].
pub const AIRABLE_KIND: &str = "airable";

/// The description of airable radio station `id` that a KEF and a B&O speaker both play.
pub fn airable_station_media(id: &str) -> serde_json::Value {
    serde_json::json!({ "airable": { "radioId": id } })
}

/// A radio station found by a speaker's own radio search ([`SpeakerBackend::search_radio`]).
#[derive(Clone, Debug, PartialEq)]
pub struct RadioHit {
    /// airable station id.
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
}

/// Speaker kinds that play airable radio stations by their id ([`airable_radio_id`]).
pub fn plays_airable_radio(kind: &str) -> bool {
    [SpeakerKind::KefStream800, SpeakerKind::Beo]
        .iter()
        .any(|k| k.as_str().eq_ignore_ascii_case(kind))
}

/// Local control API of one speaker.
#[async_trait]
pub trait SpeakerBackend: Send + Sync {
    async fn status(&self) -> Result<SpeakerStatus>;
    async fn play(&self) -> Result<()>;
    async fn pause(&self) -> Result<()>;
    /// `level` is 0–100. [`SpeakerBackend::run`] clamps it; backends clamp again, as the method
    /// can be called directly.
    async fn set_volume(&self, level: u8) -> Result<()>;
    async fn power(&self, on: bool) -> Result<()>;
    /// Jump to `seconds` into the current track; speakers without seek refuse it.
    async fn seek(&self, seconds: u32) -> Result<()> {
        let _ = seconds;
        anyhow::bail!("seek not supported by this speaker")
    }

    /// Play a station from the description in [`SpeakerStation::media`]; speakers that cannot
    /// refuse it.
    async fn play_station(&self, media: &serde_json::Value) -> Result<()> {
        let _ = media;
        anyhow::bail!("this speaker cannot play a station description")
    }

    /// Play an item of a music service the speaker is logged into, from its `mediaRoles`.
    async fn play_item(&self, media: &serde_json::Value) -> Result<()> {
        let _ = media;
        anyhow::bail!("this speaker cannot play music service items")
    }

    /// Play an album or playlist from `start`; speakers that cannot start a list at a track
    /// play it from the beginning.
    async fn play_item_from(
        &self,
        media: &serde_json::Value,
        start: &crate::qobuz::StartTrack,
    ) -> Result<()> {
        let _ = start;
        self.play_item(media).await
    }

    /// Next (`forward`) or previous track.
    async fn skip(&self, forward: bool) -> Result<()> {
        let _ = forward;
        anyhow::bail!("skip not supported by this speaker")
    }

    /// Repeat and shuffle.
    async fn set_play_mode(&self, mode: PlayMode) -> Result<()> {
        let _ = mode;
        anyhow::bail!("repeat and shuffle not supported by this speaker")
    }

    /// One page (`start`, up to `count` rows) of a music service folder on the speaker.
    async fn browse(&self, path: &str, start: usize, count: usize) -> Result<ServiceRows> {
        let _ = (path, start, count);
        anyhow::bail!("this speaker cannot browse music services")
    }

    /// Up to `count` radio stations matching `query` in the speaker's own radio directory
    /// (a KEF: airable).
    async fn search_radio(&self, query: &str, count: usize) -> Result<Vec<RadioHit>> {
        let _ = (query, count);
        anyhow::bail!("this speaker cannot search radio stations")
    }

    /// How long a command may take; `None` uses the manager's poll timeout.
    fn command_timeout(&self) -> Option<std::time::Duration> {
        None
    }

    /// Remember what plays now, before another source (a Cast voice message) takes over the
    /// speaker. Returns whether there is something [`resume_interrupted`] can restart.
    ///
    /// [`resume_interrupted`]: SpeakerBackend::resume_interrupted
    async fn interrupt(&self) -> Result<bool> {
        Ok(false)
    }

    /// Restart what [`interrupt`] remembered. Returns whether anything was restarted.
    ///
    /// [`interrupt`]: SpeakerBackend::interrupt
    async fn resume_interrupted(&self) -> Result<bool> {
        Ok(false)
    }

    async fn run(&self, command: SpeakerCommand) -> Result<()> {
        match command {
            SpeakerCommand::Play => self.play().await,
            SpeakerCommand::Pause => self.pause().await,
            SpeakerCommand::SetVolume(level) => self.set_volume(level.min(100)).await,
            SpeakerCommand::Power(on) => self.power(on).await,
            SpeakerCommand::Seek(seconds) => self.seek(seconds).await,
            SpeakerCommand::PlayStation(media) => self.play_station(&media).await,
            SpeakerCommand::PlayItem(media) => self.play_item(&media).await,
            SpeakerCommand::PlayItemFrom(media, start) => self.play_item_from(&media, &start).await,
            SpeakerCommand::Skip(forward) => self.skip(forward).await,
            SpeakerCommand::SetPlayMode(mode) => self.set_play_mode(mode).await,
        }
    }
}

/// Build the backend for a speaker kind at `host`. Every kind has one; the `Option` lets the
/// manager's connector (and its test fakes) decline a speaker.
pub fn connect_backend(kind: SpeakerKind, host: &str) -> Option<Arc<dyn SpeakerBackend>> {
    use stream800::{Stream800, Vendor};
    match kind {
        SpeakerKind::KefStream800 => Some(Arc::new(Stream800::new(host, Vendor::Kef))),
        SpeakerKind::NaimStream800 => Some(Arc::new(Stream800::new(host, Vendor::Naim))),
        SpeakerKind::KefLegacy => Some(Arc::new(kef_legacy::KefLegacy::new(host))),
        SpeakerKind::Beo => Some(Arc::new(beo::Beo::new(host))),
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! In-memory speaker for manager and coordinator tests.

    use super::*;
    use anyhow::Context;
    use std::sync::Mutex;

    /// A connector that always hands out this fake (each test owns its own).
    pub fn connector(fake: &Arc<FakeSpeaker>) -> super::manager::Connector {
        let fake = Arc::clone(fake);
        Arc::new(move |_, _| Some(Arc::clone(&fake) as Arc<dyn SpeakerBackend>))
    }

    #[derive(Default)]
    pub struct FakeSpeaker {
        pub status: Mutex<SpeakerStatus>,
        pub commands: Mutex<Vec<SpeakerCommand>>,
        pub fail: Mutex<bool>,
        /// Record commands without applying them (a speaker that reacts late).
        pub inert: Mutex<bool>,
        /// After `Power(true)`, keep reporting standby for this many status polls.
        pub wake_polls: Mutex<u32>,
        pending_wake: Mutex<u32>,
        /// Set when `Play` arrives while the speaker is not on yet.
        pub played_while_off: Mutex<bool>,
        /// Commands fail while polls still work.
        pub fail_commands: Mutex<bool>,
        /// `interrupt` / `resume` calls (voice messages), in order.
        pub interruptions: Mutex<Vec<&'static str>>,
        /// Music service folders by path, for `browse`.
        pub folders: Mutex<std::collections::HashMap<String, ServiceRows>>,
        /// How long a volume change takes (a slow speaker such as a KEF LSX).
        pub volume_delay: Mutex<std::time::Duration>,
    }

    impl FakeSpeaker {
        pub fn with_status(status: SpeakerStatus) -> Arc<Self> {
            Arc::new(Self {
                status: Mutex::new(status),
                ..Default::default()
            })
        }

        pub fn set_failing(&self, fail: bool) {
            *self.fail.lock().unwrap() = fail;
        }

        pub fn commands(&self) -> Vec<SpeakerCommand> {
            self.commands.lock().unwrap().clone()
        }

        fn check(&self) -> Result<()> {
            if *self.fail.lock().unwrap() {
                anyhow::bail!("fake speaker offline");
            }
            Ok(())
        }

        fn record(&self, command: SpeakerCommand) -> Result<()> {
            self.check()?;
            if *self.fail_commands.lock().unwrap() {
                anyhow::bail!("fake speaker refused {command:?}");
            }
            self.commands.lock().unwrap().push(command.clone());
            if *self.inert.lock().unwrap() {
                return Ok(());
            }
            let mut status = self.status.lock().unwrap();
            match command {
                SpeakerCommand::Play => {
                    if status.power != SpeakerPower::On {
                        *self.played_while_off.lock().unwrap() = true;
                    }
                    status.mode = Some(Mode::Play)
                }
                SpeakerCommand::Pause => status.mode = Some(Mode::Pause),
                SpeakerCommand::SetVolume(level) => status.volume = level,
                SpeakerCommand::Seek(seconds) => status.position_s = i64::from(seconds),
                SpeakerCommand::Skip(_) => {}
                SpeakerCommand::SetPlayMode(mode) => status.play_mode = Some(mode),
                SpeakerCommand::PlayStation(_)
                | SpeakerCommand::PlayItem(_)
                | SpeakerCommand::PlayItemFrom(..) => {
                    status.power = SpeakerPower::On;
                    status.mode = Some(Mode::Play);
                }
                SpeakerCommand::Power(false) => status.power = SpeakerPower::Standby,
                SpeakerCommand::Power(true) => {
                    let delay = *self.wake_polls.lock().unwrap();
                    if delay == 0 {
                        status.power = SpeakerPower::On;
                    } else {
                        *self.pending_wake.lock().unwrap() = delay;
                    }
                }
            }
            Ok(())
        }
    }

    #[async_trait]
    impl SpeakerBackend for FakeSpeaker {
        async fn status(&self) -> Result<SpeakerStatus> {
            self.check()?;
            let mut pending = self.pending_wake.lock().unwrap();
            let mut status = self.status.lock().unwrap();
            if *pending > 0 {
                *pending -= 1;
                if *pending == 0 {
                    status.power = SpeakerPower::On;
                }
            }
            Ok(status.clone())
        }
        async fn play(&self) -> Result<()> {
            self.record(SpeakerCommand::Play)
        }
        async fn pause(&self) -> Result<()> {
            self.record(SpeakerCommand::Pause)
        }
        async fn set_volume(&self, level: u8) -> Result<()> {
            let delay = *self.volume_delay.lock().unwrap();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            self.record(SpeakerCommand::SetVolume(level))
        }
        async fn power(&self, on: bool) -> Result<()> {
            self.record(SpeakerCommand::Power(on))
        }
        async fn seek(&self, seconds: u32) -> Result<()> {
            self.record(SpeakerCommand::Seek(seconds))
        }
        async fn play_station(&self, media: &serde_json::Value) -> Result<()> {
            self.record(SpeakerCommand::PlayStation(Arc::new(media.clone())))
        }
        async fn play_item(&self, media: &serde_json::Value) -> Result<()> {
            self.record(SpeakerCommand::PlayItem(Arc::new(media.clone())))
        }
        async fn play_item_from(
            &self,
            media: &serde_json::Value,
            start: &crate::qobuz::StartTrack,
        ) -> Result<()> {
            self.record(SpeakerCommand::PlayItemFrom(
                Arc::new(media.clone()),
                start.clone(),
            ))
        }
        async fn skip(&self, forward: bool) -> Result<()> {
            self.record(SpeakerCommand::Skip(forward))
        }
        async fn set_play_mode(&self, mode: PlayMode) -> Result<()> {
            self.record(SpeakerCommand::SetPlayMode(mode))
        }
        async fn browse(&self, path: &str, start: usize, count: usize) -> Result<ServiceRows> {
            self.check()?;
            let folders = self.folders.lock().unwrap();
            let folder = folders
                .get(path)
                .with_context(|| format!("no folder {path}"))?;
            Ok(ServiceRows {
                total: folder.total,
                rows: folder
                    .rows
                    .iter()
                    .skip(start)
                    .take(count)
                    .cloned()
                    .collect(),
            })
        }
        async fn interrupt(&self) -> Result<bool> {
            self.check()?;
            self.interruptions.lock().unwrap().push("interrupt");
            Ok(true)
        }
        async fn resume_interrupted(&self) -> Result<bool> {
            self.check()?;
            self.interruptions.lock().unwrap().push("resume");
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeSpeaker;
    use super::*;

    #[test]
    fn kind_ids_round_trip() {
        for kind in [
            SpeakerKind::KefStream800,
            SpeakerKind::NaimStream800,
            SpeakerKind::KefLegacy,
            SpeakerKind::Beo,
        ] {
            assert_eq!(kind.as_str().parse::<SpeakerKind>().unwrap(), kind);
        }
        assert_eq!(
            " KEF_Legacy ".parse::<SpeakerKind>().unwrap(),
            SpeakerKind::KefLegacy
        );
        assert!("sonos".parse::<SpeakerKind>().is_err());
    }

    #[test]
    fn every_kind_has_a_backend() {
        assert!(connect_backend(SpeakerKind::KefStream800, "192.168.1.2").is_some());
        assert!(connect_backend(SpeakerKind::NaimStream800, "192.168.1.3").is_some());
        assert!(connect_backend(SpeakerKind::KefLegacy, "192.168.1.4").is_some());
        assert!(connect_backend(SpeakerKind::Beo, "192.168.1.5").is_some());
    }

    #[test]
    fn is_playing_requires_power_and_play_mode() {
        let mut status = SpeakerStatus {
            mode: Some(Mode::Play),
            ..Default::default()
        };
        assert!(status.is_playing());
        status.power = SpeakerPower::Standby;
        assert!(!status.is_playing());
        assert!(!SpeakerStatus::unreachable().is_playing());
    }

    #[tokio::test]
    async fn run_dispatches_and_clamps_volume() {
        let speaker = FakeSpeaker::with_status(SpeakerStatus::default());
        speaker.run(SpeakerCommand::SetVolume(150)).await.unwrap();
        speaker.run(SpeakerCommand::Power(false)).await.unwrap();
        speaker.run(SpeakerCommand::Play).await.unwrap();
        assert_eq!(
            speaker.commands(),
            vec![
                SpeakerCommand::SetVolume(100),
                SpeakerCommand::Power(false),
                SpeakerCommand::Play
            ]
        );
        let status = speaker.status().await.unwrap();
        assert_eq!(status.volume, 100);
        assert_eq!(status.power, SpeakerPower::Standby);
        speaker.set_failing(true);
        assert!(speaker.pause().await.is_err());
    }

    #[test]
    fn airable_radio_ids_from_kef_and_beo() {
        use serde_json::json;
        let id = "1268859263043850";
        let kef = json!({"path": format!("airable:https://8.airable.io/id/airable/radio/{id}")});
        assert_eq!(airable_radio_id(&kef), Some(id));
        assert_eq!(
            airable_radio_id(&json!({"beoradio": {"stationId": id}})),
            Some(id)
        );
        for other in [
            json!({"path": "airable:https://8.airable.io/id/qobuz/album/1"}),
            json!({"path": "vtuner:abc"}),
            json!({"beoradio": {"stationId": ""}}),
            json!({"audiopath": "tunein:station:s1"}),
        ] {
            assert_eq!(airable_radio_id(&other), None, "{other}");
        }
        assert!(plays_airable_radio("beo") && plays_airable_radio("kef_stream800"));
        assert!(!plays_airable_radio("naim_stream800") && !plays_airable_radio("kef_legacy"));
    }
}
