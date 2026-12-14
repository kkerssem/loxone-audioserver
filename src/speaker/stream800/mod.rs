//! StreamUnlimited ("Stream800") speakers: KEF W2 platform (LS60, LSX II, LS50 Wireless II) and
//! Naim Mu-so 2nd generation.
//!
//! Both expose the same local HTTP API on port 80: `GET /api/getData?path=…&roles=value` and
//! `POST /api/setData`. Power differs by vendor:
//! - KEF: `settings:/kef/play/physicalSource`, which is also the active input. In standby it
//!   reads `standby` (auto-standby) or `powerOn` (standby from the KEF app — verified on an LS60:
//!   the app shows standby while the source is `powerOn`). Waking selects an input.
//! - Naim: its own API on port 15081, `GET /power` (`system`: `on` / `lona`) and
//!   `PUT /power?system=on|lona`. `GET /nowplaying?cmd=play` restarts a stopped radio station.
//!
//! Live radio (vTuner, airable) lists no `pause` control: the toggle is ignored (Naim) or
//! answered with HTTP 500 (KEF LS60). Pause therefore sends `stop`, which clears the player
//! data, so `play` cannot resume it. Play restarts it through the Naim `/nowplaying` resume, or
//! by sending `play` with the stopped stream's `mediaRoles` (both vendors; verified on an LS60).
//! While it can, the stopped station is reported as paused, not as an empty player.
//!
//! The API is unofficial (reverse-engineered; reference: pykefcontrol). Paths were checked
//! against an LS60 and a Mu-so Qb 2 on 2026-11-14.

use crate::net_util::json_str;
use std::time::Duration;

use std::sync::Mutex;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use tracing::{debug, warn};

use crate::player_state::Mode;
use crate::upnp::stream::{RelayPolicy, RelayProfile, UpnpRadio, RADIO_PLAY_TIMEOUT};

use super::{
    PlayMode, RepeatMode, ServiceRows, SpeakerBackend, SpeakerPower, SpeakerStation, SpeakerStatus,
    STATION_AUDIOPATH_PREFIX,
};

mod parse;
use parse::*;

const PATH_PLAYER_DATA: &str = "player:player/data";
const PATH_PLAY_TIME: &str = "player:player/data/playTime";
const PATH_PLAYER_CONTROL: &str = "player:player/control";
/// Rows on each side of the Loxone App's position searched for a tapped track.
const TRACK_INDEX_SLACK: usize = 3;
const PATH_VOLUME: &str = "player:volume";
const PATH_MUTE: &str = "settings:/mediaPlayer/mute";
/// Repeat and shuffle in one setting (`playerPlayMode`; LS60 and Mu-so, 2026-12-06).
const PATH_PLAY_MODE: &str = "settings:/mediaPlayer/playMode";
const PATH_KEF_SOURCE: &str = "settings:/kef/play/physicalSource";
const NAIM_PORT: u16 = 15081;

/// How long a sent play/pause toggle counts as the speaker's state. The speaker reports the
/// new state a moment late; a second command in that gap must not read the old state and
/// toggle back (double tap, or the same command arriving on both 7091 and 7095).
const TOGGLE_SETTLE: Duration = Duration::from_secs(3);
/// Re-reads of a transitional player state (e.g. buffering) before deciding on play/pause.
const STATE_REREADS: u32 = 3;
const STATE_REREAD_DELAY: Duration = Duration::from_millis(300);
/// One request of a command. A sleeping speaker answers slowly (a Mu-so's port 15081 took 3 s
/// on 2026-11-21), past the poll timeout, so a command waits longer.
const COMMAND_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// A `getRows` page: a KEF fetches a Qobuz search from airable's servers, and a fresh track
/// search took 2.3 s (LS60, 2026-12-05), past the client's default.
const BROWSE_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);

/// How a stream play waits for a speaker it had to wake first.
#[derive(Clone, Copy, Debug)]
struct WakeTiming {
    /// Longest wait for the woken speaker to report it is on and to take the play.
    timeout: Duration,
    /// Pause between checks and between play attempts.
    retry: Duration,
    /// How long the woken player may stay stopped before the play is sent once more: a play
    /// sent while the speaker is still starting up can be accepted and then dropped.
    play_check: Duration,
}

impl WakeTiming {
    const DEFAULT: Self = Self {
        timeout: Duration::from_secs(12),
        retry: Duration::from_millis(750),
        play_check: Duration::from_secs(4),
    };
}

/// What play/pause needs to know about the player.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PlayerView {
    state: String,
    /// Stopped with an empty queue (after standby): `play` would fail.
    nothing_to_resume: bool,
    /// `false` for live radio, which has no `pause` control: it is stopped instead.
    can_pause: bool,
    /// Live stream description (`mediaRoles` with a `path`) that `play` can restart after a
    /// stop clears the player.
    replay_media: Option<Value>,
    /// Play session id (`playId.timestamp`), see [`play_session`].
    play_session: String,
}

/// Live stream stopped by pause and kept so play can replay it (see
/// [`Stream800::resume_cleared_player`]).
#[derive(Clone, Debug, PartialEq)]
struct LiveStream {
    media: Value,
    /// Play session it runs under. `None` right after a replay, until a poll adopts the new
    /// session. A poll that sees a different session playing drops the stream.
    session: Option<String>,
}

/// A control sent less than [`TOGGLE_SETTLE`] ago and the state it leads to (`playing`,
/// `paused` or `stopped`).
#[derive(Clone, Copy, Debug)]
struct Pending {
    state: &'static str,
    /// `None` when unknown (after a Naim resume, which may be radio or a pausable track).
    can_pause: Option<bool>,
    sent: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Kef,
    Naim,
}

pub struct Stream800 {
    host: String,
    vendor: Vendor,
    http: reqwest::Client,
    /// Naim API base, `http://<host>:15081` on real devices.
    naim_base: String,
    /// Last play/pause/stop sent: the player state it leads to.
    pending_toggle: Mutex<Option<Pending>>,
    /// KEF: last real input seen (`wifi`, `tv`, …), selected again to wake the speaker.
    last_input: Mutex<Option<String>>,
    /// Live stream stopped by pause, replayed by the next play on the cleared player. Dropped
    /// when another stream plays, on standby and on power off, so a later wake does not
    /// restart old radio.
    live_stream: Mutex<Option<LiveStream>>,
    /// Live stream that was playing when a voice message took the speaker over (see
    /// [`SpeakerBackend::interrupt`]); replayed from its `mediaRoles` afterwards.
    interrupted: Mutex<Option<Value>>,
    /// Last poll that played a station from the speaker's own app, shown as paused once a
    /// pause has stopped it (see [`stopped_station_as_paused`]).
    last_station: Mutex<Option<SpeakerStatus>>,
    /// Naim: power from the last `/power` lookup that answered, kept when a lookup fails.
    naim_power_seen: Mutex<Option<SpeakerPower>>,
    /// KEF: base of its airable paths (`airable:https://<n>.airable.io`), where its Qobuz
    /// items are; looked up once, on the first Qobuz item played.
    airable_base: Mutex<Option<String>>,
    /// KEF: signed `setData` on port 4430, for writes port 80 refuses with HTTP 401
    /// (firmware 3.0: the play mode).
    kef_auth: Option<super::kef_auth::KefAuth>,
    /// Loxone radio (TuneIn, custom streams) played through the speaker's UPnP renderer.
    radio: UpnpRadio,
    /// Audiopath of our UPnP radio when a voice message took the speaker over.
    interrupted_radio: Mutex<Option<String>>,
    wake: WakeTiming,
}

/// How the renderer gets radio streams: a Mu-so fetches HTTPS and Ogg FLAC itself, an LS60
/// closes the connection for internet radio URLs and plays them through the relay.
fn radio_relay_policy(vendor: Vendor) -> RelayPolicy {
    match vendor {
        Vendor::Naim => RelayPolicy::WhenNeeded,
        Vendor::Kef => RelayPolicy::Always(RelayProfile::Plain),
    }
}

impl Stream800 {
    /// Our UPnP radio in the status, when it is what the speaker plays (`serviceID: UPnP`).
    fn present_radio(&self, mut status: SpeakerStatus) -> SpeakerStatus {
        let renderer = status.source == "upnp";
        self.radio.present(&mut status, renderer);
        status
    }

    pub fn new(host: &str, vendor: Vendor) -> Self {
        let http = crate::net_util::http_client(Duration::from_millis(1500));
        Self {
            host: host.to_string(),
            vendor,
            http,
            naim_base: format!("http://{host}:{NAIM_PORT}"),
            pending_toggle: Mutex::new(None),
            last_input: Mutex::new(None),
            live_stream: Mutex::new(None),
            interrupted: Mutex::new(None),
            last_station: Mutex::new(None),
            naim_power_seen: Mutex::new(None),
            airable_base: Mutex::new(None),
            kef_auth: (vendor == Vendor::Kef).then(|| super::kef_auth::KefAuth::new(host)),
            radio: UpnpRadio::new(host, radio_relay_policy(vendor)),
            interrupted_radio: Mutex::new(None),
            wake: WakeTiming::DEFAULT,
        }
    }

    async fn get_data(&self, path: &str) -> Result<Value> {
        self.get_data_request(path, None).await
    }

    /// [`Self::get_data`] with a command's longer timeout.
    async fn get_data_within(&self, path: &str, timeout: Duration) -> Result<Value> {
        self.get_data_request(path, Some(timeout)).await
    }

    async fn get_data_request(&self, path: &str, timeout: Option<Duration>) -> Result<Value> {
        let url = format!("http://{}/api/getData", self.host);
        let mut request = self
            .http
            .get(&url)
            .query(&[("path", path), ("roles", "value")]);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let body: Value = request
            .send()
            .await
            .map_err(|e| request_error(&format!("getData {path}"), e))?
            .json()
            .await
            .with_context(|| format!("getData {path}: invalid json"))?;
        unwrap_get_data(path, body)
    }

    /// `setData` on port 80; a KEF write refused there with HTTP 401 goes signed to port 4430
    /// ([`super::kef_auth`]).
    async fn set_data(&self, path: &str, role: &str, value: Value) -> Result<()> {
        let url = format!("http://{}/api/setData", self.host);
        let response = self
            .http
            .post(&url)
            .timeout(COMMAND_REQUEST_TIMEOUT)
            .json(&json!({ "path": path, "role": role, "value": &value }))
            .send()
            .await
            .map_err(|e| request_error(&format!("setData {path}"), e))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            if let Some(auth) = &self.kef_auth {
                debug!(host = %self.host, path, "setData refused on port 80; signing it");
                return auth.set_data(path, role, value).await;
            }
        }
        if !response.status().is_success() {
            bail!("setData {path}: http {}", response.status());
        }
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if let Some(err) = body.get("error") {
            bail!("setData {path}: {err}");
        }
        Ok(())
    }

    /// Index of `start.track` in the list at `path`, looked for in a few rows around the
    /// position the Loxone App sent (the nearest match wins).
    async fn track_index(
        &self,
        path: &str,
        start: &crate::qobuz::StartTrack,
    ) -> Result<Option<usize>> {
        let from = start.position.saturating_sub(TRACK_INDEX_SLACK);
        let rows = self.get_rows(path, from, TRACK_INDEX_SLACK * 2 + 1).await?;
        Ok(rows
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.get("path")
                    .and_then(Value::as_str)
                    .is_some_and(|p| crate::qobuz::loxone_id(p) == start.track)
            })
            .map(|(i, _)| from + i)
            .min_by_key(|i| i.abs_diff(start.position)))
    }

    /// One page of a folder: `getRows` answers `{"rows":[…],"rowsCount":n}`. Its `to` is
    /// inclusive (`from=0&to=3` returns four rows; Mu-so Qb 2, 2026-11-18).
    async fn get_rows(&self, path: &str, start: usize, count: usize) -> Result<ServiceRows> {
        if count == 0 {
            return Ok(ServiceRows::default());
        }
        let url = format!("http://{}/api/getRows", self.host);
        let body: Value = self
            .http
            .get(&url)
            .timeout(BROWSE_REQUEST_TIMEOUT)
            .query(&[
                ("path", path),
                ("roles", "@all"),
                ("from", &start.to_string()),
                ("to", &(start + count - 1).to_string()),
            ])
            .send()
            .await
            .with_context(|| format!("getRows {path}"))?
            .json()
            .await
            .with_context(|| format!("getRows {path}: invalid json"))?;
        parse_rows(path, body)
    }

    /// A node's own description (`getData` with `roles=@all`), as `play` takes it in
    /// `mediaRoles`. An airable radio station plays from this one, not from a description
    /// built from its path alone (LS60 answers HTTP 500, 2026-12-13).
    async fn get_item(&self, path: &str) -> Result<Value> {
        let url = format!("http://{}/api/getData", self.host);
        let body: Value = self
            .http
            .get(&url)
            .timeout(BROWSE_REQUEST_TIMEOUT)
            .query(&[("path", path), ("roles", "@all")])
            .send()
            .await
            .map_err(|e| request_error(&format!("getData {path}"), e))?
            .json()
            .await
            .with_context(|| format!("getData {path}: invalid json"))?;
        // `roles=@all` answers the object itself; errors and `roles=value` come as usual.
        let mut item = if body.is_object() && body.get("error").is_none() {
            body
        } else {
            unwrap_get_data(path, body)?
        };
        if item.get("path").is_none() {
            item["path"] = json!(path);
        }
        Ok(item)
    }

    /// KEF: the base of its airable paths, from the `Qobuz` row of its `airable:` folder.
    async fn airable_base(&self) -> Result<String> {
        if let Some(base) = self.airable_base.lock().ok().and_then(|b| b.clone()) {
            return Ok(base);
        }
        let folder = self.get_rows("airable:", 0, 50).await?;
        let base = folder
            .rows
            .iter()
            .filter_map(|row| row.get("path").and_then(Value::as_str))
            .find_map(parse::airable_service_base)
            .context("no qobuz or radio in the speaker's airable services")?;
        if let Ok(mut cached) = self.airable_base.lock() {
            *cached = Some(base.clone());
        }
        Ok(base)
    }

    async fn naim_power(&self, timeout: Option<Duration>) -> Result<Value> {
        let url = format!("{}/power", self.naim_base);
        let mut request = self.http.get(&url);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request
            .send()
            .await
            .map_err(|e| request_error("naim power lookup", e))?;
        Ok(response.json().await?)
    }

    /// Whether the speaker is on, read with a command's patience (a sleeping Mu-so answers
    /// its power lookup slowly).
    async fn is_on(&self) -> Result<bool> {
        match self.vendor {
            Vendor::Kef => {
                let source = self
                    .get_data_within(PATH_KEF_SOURCE, COMMAND_REQUEST_TIMEOUT)
                    .await?;
                Ok(kef_power(&source) == SpeakerPower::On)
            }
            Vendor::Naim => {
                let power = self.naim_power(Some(COMMAND_REQUEST_TIMEOUT)).await?;
                Ok(naim_power(&power) == SpeakerPower::On)
            }
        }
    }

    /// Before playing a stream or a service item: wake the speaker straight into network
    /// playback. A KEF on another input (TV, optical) is switched to Wi-Fi as well; waking it
    /// with its last input would start that input instead. Returns whether it had to wake (or
    /// switch input).
    async fn wake_for_stream(&self) -> Result<bool> {
        let woke = match self.vendor {
            Vendor::Kef => {
                let source = self
                    .get_data_within(PATH_KEF_SOURCE, COMMAND_REQUEST_TIMEOUT)
                    .await?;
                // Also counts as a wake: right after an input switch the play can be dropped.
                let switch = kef_physical_source(&source) != Some("wifi");
                if switch {
                    self.select_kef_source("wifi").await?;
                }
                switch
            }
            Vendor::Naim => {
                let asleep = match self.naim_power(Some(COMMAND_REQUEST_TIMEOUT)).await {
                    Ok(power) => naim_power(&power) != SpeakerPower::On,
                    Err(e) => {
                        // Waking an awake Naim does no harm; skipping the wake of a sleeping
                        // one loses the play.
                        debug!(host = %self.host, error = %e, "naim power lookup failed; waking anyway");
                        true
                    }
                };
                if asleep {
                    if let Err(e) = self.set_naim_power(true).await {
                        debug!(host = %self.host, error = %e, "naim wake failed; playing anyway");
                    }
                }
                asleep
            }
        };
        if !woke {
            return Ok(false);
        }
        let deadline = Instant::now() + self.wake.timeout;
        while Instant::now() < deadline {
            if self.is_on().await.unwrap_or(false) {
                return Ok(true);
            }
            tokio::time::sleep(self.wake.retry).await;
        }
        debug!(host = %self.host, "speaker not on after wake timeout");
        Ok(true)
    }

    /// Wake the speaker if needed, then play `media`. A speaker that just woke may refuse the
    /// play, or take it and drop it while it starts up: it is sent again until it plays or the
    /// wake timeout passes.
    async fn play_after_wake(&self, media: &Value) -> Result<()> {
        self.send_play_after_wake(json!({ "control": "play", "mediaRoles": media }))
            .await
    }

    /// [`Self::play_after_wake`] with the whole `player:player/control` request.
    async fn send_play_after_wake(&self, body: Value) -> Result<()> {
        let woke = self.wake_for_stream().await?;
        if !woke {
            return self.set_data(PATH_PLAYER_CONTROL, "activate", body).await;
        }
        let deadline = Instant::now() + self.wake.timeout;
        loop {
            match self
                .set_data(PATH_PLAYER_CONTROL, "activate", body.clone())
                .await
            {
                Ok(()) if self.starts_playing(deadline).await => return Ok(()),
                Ok(()) => {}
                Err(e) if Instant::now() >= deadline => return Err(e),
                Err(e) => {
                    debug!(host = %self.host, error = %e, "play after wake refused; retrying");
                    tokio::time::sleep(self.wake.retry).await;
                }
            }
            if Instant::now() >= deadline {
                debug!(host = %self.host, "woken speaker did not start playing");
                return Ok(());
            }
        }
    }

    /// Whether the player leaves `stopped` within [`WakeTiming::play_check`] (or `deadline`).
    async fn starts_playing(&self, deadline: Instant) -> bool {
        let until = deadline.min(Instant::now() + self.wake.play_check);
        loop {
            if let Ok(view) = self.player_view().await {
                if matches!(
                    view.state.as_str(),
                    "playing" | "buffering" | "transitioning"
                ) {
                    return true;
                }
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(self.wake.retry).await;
        }
    }

    async fn select_kef_source(&self, source: &str) -> Result<()> {
        self.set_data(
            PATH_KEF_SOURCE,
            "value",
            json!({ "type": "kefPhysicalSource", "kefPhysicalSource": source }),
        )
        .await
    }

    async fn set_naim_power(&self, on: bool) -> Result<()> {
        let system = if on { "on" } else { "lona" };
        let url = format!("{}/power", self.naim_base);
        let response = self
            .http
            .put(&url)
            .timeout(COMMAND_REQUEST_TIMEOUT)
            .query(&[("system", system)])
            .send()
            .await
            .map_err(|e| request_error("naim power", e))?;
        if !response.status().is_success() {
            bail!("naim power: http {}", response.status());
        }
        Ok(())
    }

    async fn naim_now_playing(&self, url: &str) -> Result<Value> {
        let response = self.http.get(url).send().await?;
        if !response.status().is_success() {
            bail!("http {}", response.status());
        }
        Ok(response.json().await?)
    }

    /// Naim: restart what `/nowplaying` remembers (e.g. a radio station after `stop`, which
    /// clears the port-80 player data). Returns whether a resume was sent.
    async fn naim_resume(&self) -> Result<bool> {
        let url = format!("{}/nowplaying", self.naim_base);
        let now_playing = match self.naim_now_playing(&url).await {
            Ok(now_playing) => now_playing,
            Err(e) => {
                // Same as the power lookup on this port: a hiccup is not a failed command.
                debug!(host = %self.host, error = %e, "naim nowplaying lookup failed");
                return Ok(false);
            }
        };
        if !naim_can_resume(&now_playing) {
            return Ok(false);
        }
        // Verified on a Mu-so Qb 2: `GET` restarts the station; `PUT` answers 200 but does nothing.
        let response = self.http.get(&url).query(&[("cmd", "play")]).send().await?;
        if !response.status().is_success() {
            bail!("naim resume: http {}", response.status());
        }
        Ok(true)
    }

    /// Power and (KEF only) physical input. KEF reads both from one source request. A failed
    /// Naim power lookup (separate port 15081) assumes on, so a hiccup there does not mark a
    /// speaker that answers on port 80 as unreachable.
    async fn power_and_source(&self) -> Result<(SpeakerPower, Option<String>)> {
        match self.vendor {
            Vendor::Kef => {
                let source = self.get_data(PATH_KEF_SOURCE).await?;
                let input = kef_physical_source(&source).map(str::to_string);
                if let Some(input) = input.as_deref().filter(|i| is_kef_input(i)) {
                    *self.last_input.lock().expect("input lock") = Some(input.to_string());
                }
                Ok((kef_power(&source), input))
            }
            Vendor::Naim => {
                let mut seen = *self.naim_power_seen.lock().expect("power lock");
                match self.naim_power(None).await {
                    Ok(power) => seen = Some(naim_power(&power)),
                    Err(e) => {
                        // Keep what the last lookup said: assuming on would skip the wake of a
                        // sleeping speaker, whose lookup is the one that is slow.
                        debug!(host = %self.host, error = %e, "naim power lookup failed; keeping last state");
                    }
                }
                *self.naim_power_seen.lock().expect("power lock") = seen;
                Ok((seen.unwrap_or(SpeakerPower::On), None))
            }
        }
    }

    async fn control(&self, action: &str) -> Result<()> {
        self.set_data(
            PATH_PLAYER_CONTROL,
            "activate",
            json!({ "control": action }),
        )
        .await
    }

    async fn player_view(&self) -> Result<PlayerView> {
        Ok(player_view(&self.get_data(PATH_PLAYER_DATA).await?))
    }

    /// Player view, re-read a few times while the state is transitional (e.g. `buffering`).
    async fn settled_player_view(&self) -> Result<PlayerView> {
        let mut view = self.player_view().await?;
        for _ in 0..STATE_REREADS {
            if is_settled_state(&view.state) {
                break;
            }
            tokio::time::sleep(STATE_REREAD_DELAY).await;
            view = self.player_view().await?;
        }
        Ok(view)
    }

    /// Move to `want_playing` (see [`control_for`]). Within [`TOGGLE_SETTLE`] of the last control
    /// the state it leads to is taken as current instead of the speaker's (possibly stale) one.
    async fn set_playing(&self, want_playing: bool) -> Result<()> {
        let pending = *self.pending_toggle.lock().expect("toggle lock");
        // The player data read for this command, if any (reused by the stop path).
        let mut read = None;
        let (state, can_pause) = match assumed_state(pending, Instant::now()) {
            // Just stopped: the speaker may still read `playing`, but its player is being
            // cleared. Play goes straight to the resume path; a repeated pause does nothing.
            Some(p) if p.state == "stopped" => {
                return if want_playing {
                    self.resume_cleared_player().await
                } else {
                    Ok(())
                };
            }
            Some(Pending {
                state,
                can_pause: Some(can_pause),
                ..
            }) => (state.to_string(), can_pause),
            Some(Pending {
                state,
                can_pause: None,
                ..
            }) => {
                // State known from the last control; whether it pauses comes from the speaker.
                let view = self.player_view().await.ok();
                let can_pause = view.as_ref().is_none_or(|v| v.can_pause);
                read = Some(view);
                (state.to_string(), can_pause)
            }
            None => {
                let view = self.settled_player_view().await?;
                if want_playing && view.nothing_to_resume {
                    return self.resume_cleared_player().await;
                }
                let state = (view.state.clone(), view.can_pause);
                read = Some(Some(view));
                state
            }
        };
        let Some(action) = control_for(&state, want_playing, can_pause) else {
            return Ok(());
        };
        if action == "stop" {
            let view = match read {
                Some(view) => view,
                None => self.player_view().await.ok(),
            };
            self.save_live_stream(view);
        }
        self.control(action).await?;
        // Replaces any earlier pending toggle, so a stop is never followed by a stale target.
        self.remember(state_after(action, want_playing), Some(can_pause));
        Ok(())
    }

    /// Keep the live stream about to be stopped. Without a replayable description (read failed,
    /// or no `path`) a stream already kept (e.g. just replayed) stays; with neither, play can only
    /// restart it through the Naim resume.
    fn save_live_stream(&self, view: Option<PlayerView>) {
        let fresh = view.and_then(|v| {
            v.replay_media.map(|media| LiveStream {
                media,
                session: Some(v.play_session),
            })
        });
        let mut saved = self.live_stream.lock().expect("stream lock");
        match fresh {
            Some(stream) => *saved = Some(stream),
            None if saved.is_some() => {}
            None if self.vendor == Vendor::Naim => {
                debug!(host = %self.host, "stopping live radio without a replayable stream");
            }
            None => {
                warn!(host = %self.host, "stopping live radio without a replayable stream; play cannot restart it");
            }
        }
    }

    fn remember(&self, state: &'static str, can_pause: Option<bool>) {
        *self.pending_toggle.lock().expect("toggle lock") = Some(Pending {
            state,
            can_pause,
            sent: Instant::now(),
        });
    }

    /// Play on a stopped player with no track (after standby, or live radio after `stop`):
    /// port-80 `play` would fail ("Directory is empty"). A Naim restarts what its 15081
    /// `/nowplaying` remembers; otherwise the live stream stopped by the last pause is replayed
    /// from its `mediaRoles` (verified on an LS60 with airable radio, 2026-11-14). With neither,
    /// the speaker can only be woken — music is started from its app.
    async fn resume_cleared_player(&self) -> Result<()> {
        if self.vendor == Vendor::Naim {
            match self.naim_resume().await {
                Ok(true) => {
                    // What resumed (radio or a pausable track) is read from the speaker on
                    // the next pause.
                    self.remember("playing", None);
                    return Ok(());
                }
                Ok(false) => {}
                Err(e) => {
                    debug!(host = %self.host, error = %e, "naim resume failed; trying the kept stream");
                }
            }
        }
        let media = self
            .live_stream
            .lock()
            .expect("stream lock")
            .as_ref()
            .map(|stream| stream.media.clone());
        let Some(media) = media else {
            debug!(host = %self.host, "play ignored: nothing to resume");
            return Ok(());
        };
        // On error the stream stays kept, so another play can retry.
        self.replay_stream(media).await
    }

    /// Play a live stream from its `mediaRoles` and keep it, so a pause (which stops live
    /// radio) and play restart it.
    async fn replay_stream(&self, media: Value) -> Result<()> {
        self.set_data(
            PATH_PLAYER_CONTROL,
            "activate",
            json!({ "control": "play", "mediaRoles": media.clone() }),
        )
        .await?;
        self.keep_replayed_stream(media);
        Ok(())
    }

    /// Keep a live stream just played from its `mediaRoles`, so a pause stops it and play
    /// replays it.
    fn keep_replayed_stream(&self, media: Value) {
        *self.live_stream.lock().expect("stream lock") = Some(LiveStream {
            media,
            session: None,
        });
        // The replayed stream is live radio: a pause right after must stop it, even before the
        // speaker reports it as live.
        self.remember("playing", Some(false));
    }

    /// Remember the station a poll plays, and show it as paused while the player reads as
    /// stopped and play can restart it: on a Naim through `/nowplaying`, otherwise from the
    /// live stream kept by the pause.
    fn present_stopped_station(&self, status: SpeakerStatus) -> SpeakerStatus {
        let mut last = self.last_station.lock().expect("station lock");
        if status.power != SpeakerPower::On {
            *last = None;
            return status;
        }
        if status.mode == Some(Mode::Play) {
            *last = status.station.is_some().then(|| status.clone());
            return status;
        }
        let can_restart =
            self.vendor == Vendor::Naim || self.live_stream.lock().expect("stream lock").is_some();
        stopped_station_as_paused(&status, last.as_ref(), can_restart).unwrap_or(status)
    }

    /// Track the kept live stream from a poll: standby drops it; while playing, a stream just
    /// replayed adopts the new session and any other session drops it. A late `playing` read of
    /// the stopped session itself keeps it.
    fn observe_live_stream(&self, status: &SpeakerStatus) {
        let mut saved = self.live_stream.lock().expect("stream lock");
        if status.power != SpeakerPower::On {
            *saved = None;
            return;
        }
        if status.mode != Some(Mode::Play) {
            return;
        }
        let Some(stream) = saved.as_mut() else {
            return;
        };
        match &stream.session {
            None if !status.play_session.is_empty() => {
                stream.session = Some(status.play_session.clone());
            }
            Some(session) if *session != status.play_session => *saved = None,
            _ => {}
        }
    }
}

#[async_trait]
impl SpeakerBackend for Stream800 {
    async fn status(&self) -> Result<SpeakerStatus> {
        let (power, source) = self.power_and_source().await?;
        if power == SpeakerPower::Standby {
            let status = SpeakerStatus {
                power,
                ..Default::default()
            };
            self.observe_live_stream(&status);
            return Ok(self.present_radio(self.present_stopped_station(status)));
        }
        let (player_data, volume, mute, play_time, play_mode) = tokio::join!(
            self.get_data(PATH_PLAYER_DATA),
            self.get_data(PATH_VOLUME),
            self.get_data(PATH_MUTE),
            self.get_data(PATH_PLAY_TIME),
            self.get_data(PATH_PLAY_MODE),
        );
        let mut status = parse_status(
            power,
            &player_data?,
            &volume?,
            mute.ok().as_ref(),
            play_time.ok().as_ref(),
            source.as_deref(),
        );
        status.play_mode = play_mode.ok().as_ref().and_then(parse_play_mode);
        self.observe_live_stream(&status);
        Ok(self.present_radio(self.present_stopped_station(status)))
    }

    async fn play(&self) -> Result<()> {
        if self.radio.played().is_some() {
            return self.radio.resume().await;
        }
        self.set_playing(true).await
    }

    /// Keep the live stream that plays now (radio has a replayable `mediaRoles`). A pausable
    /// track (e.g. Qobuz) is not kept: once another source took over, `play` cannot resume it.
    async fn interrupt(&self) -> Result<bool> {
        let radio = self.radio.played().map(|played| played.audiopath);
        let ours = radio.is_some();
        *self.interrupted_radio.lock().expect("interrupted lock") = radio;
        if ours {
            *self.interrupted.lock().expect("interrupted lock") = None;
            return Ok(true);
        }
        let view = self.player_view().await?;
        let media = (view.state == "playing")
            .then_some(view.replay_media)
            .flatten();
        let resumable = media.is_some();
        *self.interrupted.lock().expect("interrupted lock") = media;
        Ok(resumable)
    }

    /// Replay the live stream kept by [`interrupt`](SpeakerBackend::interrupt), the same way
    /// play restarts stopped radio (`play` with its `mediaRoles`). Verified after a Cast voice
    /// message on an LS60 (airable) and a Mu-so Qb 2 (vTuner), 2026-11-15.
    async fn resume_interrupted(&self) -> Result<bool> {
        let radio = self
            .interrupted_radio
            .lock()
            .expect("interrupted lock")
            .take();
        if let Some(audiopath) = radio {
            self.radio
                .play_audiopath(&audiopath, false, Duration::ZERO)
                .await?;
            return Ok(true);
        }
        let Some(media) = self.interrupted.lock().expect("interrupted lock").take() else {
            return Ok(false);
        };
        self.set_data(
            PATH_PLAYER_CONTROL,
            "activate",
            json!({ "control": "play", "mediaRoles": media.clone() }),
        )
        .await?;
        // Kept like a stream replayed by play, so a pause right after (which stops live radio,
        // perhaps reading the message's player data) can still restart it; the next poll
        // adopts the new session.
        *self.live_stream.lock().expect("stream lock") = Some(LiveStream {
            media,
            session: None,
        });
        // Live radio again: a pause right after must stop it.
        self.remember("playing", Some(false));
        Ok(true)
    }

    async fn pause(&self) -> Result<()> {
        if self.radio.played().is_some() {
            return self.radio.stop().await;
        }
        self.set_playing(false).await
    }

    /// Set the level and, for a non-zero level on a muted speaker, unmute it: Loxone shows a
    /// muted speaker as volume 0, so raising the volume must make it audible.
    async fn play_station(&self, media: &Value) -> Result<()> {
        if let Some(audiopath) = super::radio_audiopath(media) {
            let woke = self.wake_for_stream().await?;
            return self
                .radio
                .play_audiopath(audiopath, woke, self.wake.timeout)
                .await;
        }
        // An airable station by its id alone (a B&O Radio favorite, a search hit): the KEF
        // plays it from its own description of the station (see `airable_radio_id`).
        let airable;
        let by_id = super::airable_radio_id(media).filter(|_| media.get("path").is_none());
        let media = match by_id {
            Some(id) if self.vendor == Vendor::Kef => {
                let path = parse::airable_radio_path(&self.airable_base().await?, id);
                airable = self.get_item(&path).await?;
                &airable
            }
            _ => media,
        };
        self.radio.forget();
        self.play_after_wake(media).await?;
        self.keep_replayed_stream(media.clone());
        Ok(())
    }

    /// Play an item (a `getRows` row or a description built from its path). Whether it pauses
    /// is read from the speaker on the next pause.
    async fn play_item(&self, media: &Value) -> Result<()> {
        let kef_item;
        let media = if self.vendor == Vendor::Kef && is_naim_qobuz(media) {
            let base = self.airable_base().await?;
            kef_item = crate::qobuz::kef_media(media, &base).context("not a qobuz item")?;
            &kef_item
        } else {
            media
        };
        self.radio.forget();
        self.play_after_wake(media).await?;
        self.remember("playing", None);
        Ok(())
    }

    /// The album or playlist from the tapped track: `itemInContainer` at its index (LS60 and
    /// Mu-so, 2026-12-06). The Loxone App's position is checked against the speaker's list
    /// first, a few rows around it; a track not found there plays the list from the start.
    async fn play_item_from(&self, media: &Value, start: &crate::qobuz::StartTrack) -> Result<()> {
        if !is_naim_qobuz(media) {
            return self.play_item(media).await;
        }
        let container = match self.vendor {
            Vendor::Kef => {
                let base = self.airable_base().await?;
                crate::qobuz::kef_media(media, &base).context("not a qobuz item")?
            }
            Vendor::Naim => media.clone(),
        };
        let path = container["path"].as_str().unwrap_or_default();
        let index = match self.track_index(path, start).await {
            Ok(Some(index)) => index,
            Ok(None) => {
                debug!(host = %self.host, track = %start.track, position = start.position, "track not at its position; playing the list from the start");
                return self.play_item(media).await;
            }
            Err(e) => {
                warn!(host = %self.host, error = %e, "list not read; playing it from the start");
                return self.play_item(media).await;
            }
        };
        self.radio.forget();
        self.send_play_after_wake(json!({
            "control": "play",
            "type": "itemInContainer",
            "index": index,
            "mediaRoles": container,
        }))
        .await?;
        self.remember("playing", None);
        Ok(())
    }

    /// Waking and retrying a play after it takes longer than a poll.
    fn command_timeout(&self) -> Option<Duration> {
        Some((self.wake.timeout * 2 + COMMAND_REQUEST_TIMEOUT * 3).max(RADIO_PLAY_TIMEOUT))
    }

    async fn set_play_mode(&self, mode: PlayMode) -> Result<()> {
        self.set_data(PATH_PLAY_MODE, "value", play_mode_value(mode))
            .await
    }

    /// Naim: `/nowplaying?cmd=next|prev` (port 80 `next_` / `previous` answer but do nothing on
    /// a Qobuz album, Mu-so 2026-11-18). KEF: port 80 `next` / `previous`; its `controls` list
    /// `next_`, but that answers HTTP 500 and stops the playlist (LS60, 2026-12-06).
    async fn skip(&self, forward: bool) -> Result<()> {
        if self.vendor != Vendor::Naim {
            let control = if forward { "next" } else { "previous" };
            return self
                .set_data(
                    PATH_PLAYER_CONTROL,
                    "activate",
                    json!({ "control": control }),
                )
                .await;
        }
        let url = format!("{}/nowplaying", self.naim_base);
        let cmd = if forward { "next" } else { "prev" };
        let response = self.http.get(&url).query(&[("cmd", cmd)]).send().await?;
        if !response.status().is_success() {
            bail!("naim {cmd}: http {}", response.status());
        }
        Ok(())
    }

    /// A KEF browses Qobuz under its airable service: the `qobuz:/…` folders the audioserver
    /// asks for are turned into its own ([`crate::qobuz::kef_browse_path`]).
    async fn browse(&self, path: &str, start: usize, count: usize) -> Result<ServiceRows> {
        if self.vendor == Vendor::Kef && path.starts_with("qobuz:") {
            let base = self.airable_base().await?;
            let folder = crate::qobuz::kef_browse_path(path, &base)
                .with_context(|| format!("no kef folder for {path}"))?;
            return self.get_rows(&folder, start, count).await;
        }
        self.get_rows(path, start, count).await
    }

    /// A KEF's airable radio search, as its app's Search folder submits it (LS60, 2026-12-13).
    async fn search_radio(&self, query: &str, count: usize) -> Result<Vec<super::RadioHit>> {
        if self.vendor != Vendor::Kef {
            bail!("only a kef searches airable radio");
        }
        let path = parse::airable_radio_search_path(&self.airable_base().await?, query);
        // The first rows are filters (by location, language, genre); stations follow.
        let page = self.get_rows(&path, 0, count + 5).await?;
        Ok(parse::radio_hits(&page.rows, count))
    }

    async fn seek(&self, seconds: u32) -> Result<()> {
        self.set_data(
            PATH_PLAYER_CONTROL,
            "activate",
            json!({ "control": "seekTime", "time": u64::from(seconds) * 1000 }),
        )
        .await
    }

    async fn set_volume(&self, level: u8) -> Result<()> {
        let level = level.min(100);
        self.set_data(
            PATH_VOLUME,
            "value",
            json!({ "type": "i32_", "i32_": i32::from(level) }),
        )
        .await?;
        if level > 0 {
            let muted = self
                .get_data(PATH_MUTE)
                .await
                .ok()
                .and_then(|m| m.get("bool_").and_then(Value::as_bool))
                .unwrap_or(false);
            if muted {
                self.set_data(
                    PATH_MUTE,
                    "value",
                    json!({ "type": "bool_", "bool_": false }),
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn power(&self, on: bool) -> Result<()> {
        if !on {
            // Switched off: a stream kept from before must not restart on the next wake.
            *self.live_stream.lock().expect("stream lock") = None;
            *self.last_station.lock().expect("station lock") = None;
            self.radio.forget();
        }
        match self.vendor {
            Vendor::Kef => {
                // Writing `powerOn` leaves an LS60 in its app-standby state; selecting an input
                // wakes it. Use the last input seen, or Wi-Fi.
                let target = if on {
                    self.last_input
                        .lock()
                        .expect("input lock")
                        .clone()
                        .unwrap_or_else(|| "wifi".to_string())
                } else {
                    "standby".to_string()
                };
                self.select_kef_source(&target).await
            }
            Vendor::Naim => self.set_naim_power(on).await,
        }
    }
}

#[cfg(test)]
mod tests;
