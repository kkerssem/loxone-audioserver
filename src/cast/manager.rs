//! Per-zone Cast playback state and transport routing.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use oxicast::{CastClient, CastEvent, PlayerState as CastPlayerState};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::player_state::PlayerState;
use crate::player_state::{Mode, Playerid};
use crate::radio::{build_radio_player_state, resolve_radio_audiopath, ResolvedRadioStream};

use super::session::{
    cast_load_stream, cast_pause, cast_play, cast_set_volume, cast_stop, connect_zone_cast,
};
use super::sync::{
    cast_media_session_ended, cast_player_state_to_mode, cast_receiver_lost_media_app,
    cast_volume_to_loxone, CastRemoteUpdate,
};
use tracing::{debug, info, warn};

struct RadioZoneState {
    /// Station the zone plays (as requested until the start resolves it).
    audiopath: String,
    /// The resolved stream, once the session task has started playback.
    resolved: Option<ResolvedRadioStream>,
    /// Operations for the zone's session task, which runs them in order.
    ops: mpsc::UnboundedSender<CastOp>,
    /// Closes when the session task is over (Cast stopped or disconnected).
    done: CastDone,
    /// Number of this radio session; its listener tags `SessionEnded` with it.
    session: u64,
    mode: Mode,
    volume: u8,
    muted: bool,
    /// Suppress stale Cast receiver echoes after a Loxone-initiated volume step.
    local_volume_command_at: Option<std::time::Instant>,
    local_volume_command_level: Option<u8>,
}

/// Ignore mismatched Cast volume echoes for this long after a local volume command.
const LOCAL_VOLUME_ECHO_GUARD: Duration = Duration::from_secs(2);

/// Transport operation for a zone's Cast session task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CastOp {
    Play,
    Pause,
    Volume(u8),
    /// Stop the media and disconnect; ends the task.
    Stop,
}

impl CastOp {
    fn name(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Volume(_) => "volume",
            Self::Stop => "stop",
        }
    }
}

/// Completion of a zone's Cast session task: resolves once the task has stopped or
/// disconnected its Cast device, so the next user of that device does not race it.
#[derive(Clone)]
pub struct CastDone(watch::Receiver<()>);

impl CastDone {
    /// Wait until the session task is over.
    pub async fn wait(mut self) {
        // The task never sends; `changed` fails once it drops the sender.
        while self.0.changed().await.is_ok() {}
    }
}

async fn send_session_ended(
    player_id: usize,
    session: u64,
    update_tx: &mpsc::Sender<CastRemoteUpdate>,
    reason: &str,
    force: bool,
) -> bool {
    info!(
        player_id,
        session, reason, force, "cast radio session ended"
    );
    update_tx
        .send(CastRemoteUpdate::SessionEnded {
            player_id,
            session,
            force,
        })
        .await
        .is_ok()
}

fn spawn_cast_listener(
    player_id: usize,
    session: u64,
    client: CastClient,
    update_tx: mpsc::Sender<CastRemoteUpdate>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut playback_seen = false;
        let mut session_ended = false;
        while let Some(event) = client.next_event().await {
            match event {
                CastEvent::ReceiverStatusChanged(status) => {
                    if playback_seen
                        && cast_receiver_lost_media_app(&status)
                        && send_session_ended(
                            player_id,
                            session,
                            &update_tx,
                            "receiver lost Default Media Receiver app",
                            false,
                        )
                        .await
                    {
                        session_ended = true;
                        break;
                    }
                    let (level, _) =
                        cast_volume_to_loxone(status.volume.level, status.volume.muted);
                    if update_tx
                        .send(CastRemoteUpdate::Volume {
                            player_id,
                            level,
                            muted: status.volume.muted,
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                CastEvent::MediaStatusChanged(status) => {
                    if matches!(
                        status.player_state,
                        CastPlayerState::Playing
                            | CastPlayerState::Paused
                            | CastPlayerState::Buffering
                    ) {
                        playback_seen = true;
                    }
                    if playback_seen
                        && cast_media_session_ended(&status)
                        && send_session_ended(
                            player_id,
                            session,
                            &update_tx,
                            "media idle with reason",
                            false,
                        )
                        .await
                    {
                        session_ended = true;
                        break;
                    }
                    if let Some(mode) = cast_player_state_to_mode(status.player_state) {
                        if update_tx
                            .send(CastRemoteUpdate::Transport { player_id, mode })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    // MediaStatus volume is the stream session level (defaults to 1.0), not
                    // receiver volume — do not mirror it to Loxone (causes pause → 100% bug).
                }
                CastEvent::MediaSessionEnded { .. } => {
                    let ended = send_session_ended(
                        player_id,
                        session,
                        &update_tx,
                        "MediaSessionEnded",
                        false,
                    )
                    .await;
                    if ended {
                        session_ended = true;
                        break;
                    }
                }
                CastEvent::Disconnected(reason) => {
                    warn!(player_id, ?reason, "cast disconnected; clearing radio zone");
                    let _ =
                        send_session_ended(player_id, session, &update_tx, "disconnected", true)
                            .await;
                    session_ended = true;
                    break;
                }
                _ => {}
            }
        }
        if !session_ended {
            let _ = send_session_ended(player_id, session, &update_tx, "listener exit", true).await;
        }
    })
}

/// What a zone's session task needs to start the station.
struct SessionStart {
    player_id: usize,
    session: u64,
    audiopath: String,
    volume: u8,
    discovery_timeout: Duration,
    /// The zone's previous session task, which must be over before this one uses the device.
    previous: Option<CastDone>,
}

/// Resolve the station, connect to the zone's Cast device, load the stream and set the
/// startup volume. Gives up (`Ok(None)`) before connecting or loading once `ops` is closed:
/// the zone was stopped or its session replaced meanwhile. On failure or give-up after
/// connecting, the listener is stopped and the device disconnected.
/// The URL a Cast device loads for `stream_url`: our relay when the stream is a custom
/// station's behind a login (the relay logs in; a Cast device cannot), else the stream.
async fn cast_stream_url(stream_url: &str) -> String {
    if crate::radio::stream_credentials(stream_url).await.is_none() {
        return stream_url.to_string();
    }
    match crate::upnp::stream::stream_relay() {
        Some(base) => crate::upnp::stream::relay_url(
            base,
            crate::upnp::stream::RelayProfile::Plain,
            stream_url,
        ),
        None => {
            warn!("no stream relay for a stream with a login; cast loads it without");
            stream_url.to_string()
        }
    }
}

async fn start_cast_radio(
    start: &SessionStart,
    ops: &mpsc::UnboundedReceiver<CastOp>,
    update_tx: &mpsc::Sender<CastRemoteUpdate>,
) -> Result<Option<(ResolvedRadioStream, CastClient, JoinHandle<()>)>> {
    let resolved = resolve_radio_audiopath(&start.audiopath).await?;
    if ops.is_closed() {
        return Ok(None);
    }
    let (cast_device, client) = connect_zone_cast(start.player_id, start.discovery_timeout).await?;
    let listener = spawn_cast_listener(
        start.player_id,
        start.session,
        client.clone(),
        update_tx.clone(),
    );
    let loaded = async {
        if ops.is_closed() {
            return Ok(false);
        }
        let stream_url = cast_stream_url(&resolved.stream_url).await;
        cast_load_stream(
            &client,
            &stream_url,
            &resolved.title,
            &resolved.content_type,
        )
        .await?;
        info!(
            player_id = start.player_id,
            station = %resolved.audiopath,
            cast = %cast_device.friendly_name,
            "radio playback started via cast"
        );
        cast_set_volume(&client, start.volume).await?;
        Ok(true)
    }
    .await;
    match loaded {
        Ok(true) => Ok(Some((resolved, client, listener))),
        Ok(false) | Err(_) => {
            listener.abort();
            if let Err(e) = client.disconnect().await {
                warn!(player_id = start.player_id, error = %e, "cast disconnect after failed start failed");
            }
            loaded.map(|_| None)
        }
    }
}

/// A zone's Cast radio session, off the coordinator loop: start the station and report it,
/// then run the zone's transport operations in order until it is stopped or dropped. A failed
/// operation ends the session (`SessionEnded` with `force`), so the coordinator releases the
/// zone. The zone dropping its session (stop, replace, end) closes `ops`; a start still under
/// way then gives up, and one that already loaded its stream stops it again.
async fn run_cast_session(
    start: SessionStart,
    mut ops: mpsc::UnboundedReceiver<CastOp>,
    update_tx: mpsc::Sender<CastRemoteUpdate>,
    _done: watch::Sender<()>,
) {
    let (player_id, session) = (start.player_id, start.session);
    if let Some(previous) = start.previous.clone() {
        previous.wait().await;
    }
    let started = if ops.is_closed() {
        Ok(None)
    } else {
        start_cast_radio(&start, &ops, &update_tx).await
    };
    let (resolved, client, listener) = match started {
        Ok(Some(started)) => started,
        Ok(None) => {
            debug!(
                player_id,
                session, "cast radio start dropped: zone stopped meanwhile"
            );
            return;
        }
        Err(e) => {
            let _ = update_tx
                .send(CastRemoteUpdate::Started {
                    player_id,
                    session,
                    result: Err(format!("{e:#}")),
                })
                .await;
            return;
        }
    };
    if ops.is_closed() {
        // Dropped while the stream loaded: nothing controls it any more, so stop it.
        listener.abort();
        if let Err(e) = cast_stop(&client).await {
            warn!(player_id, error = %e, "cast stop failed");
        }
        return;
    }
    let _ = update_tx
        .send(CastRemoteUpdate::Started {
            player_id,
            session,
            result: Ok(resolved),
        })
        .await;

    while let Some(op) = ops.recv().await {
        let result = match op {
            CastOp::Play => cast_play(&client).await,
            CastOp::Pause => cast_pause(&client).await,
            CastOp::Volume(level) => cast_set_volume(&client, level).await,
            CastOp::Stop => {
                listener.abort();
                if let Err(e) = cast_stop(&client).await {
                    warn!(player_id, error = %e, "cast stop failed");
                }
                return;
            }
        };
        if let Err(e) = result {
            warn!(
                player_id,
                op = op.name(),
                error = %e,
                "cast transport failed; resetting radio zone"
            );
            listener.abort();
            let _ =
                send_session_ended(player_id, session, &update_tx, "transport failed", true).await;
            break;
        }
    }
    // Dropped (the session ended) or failed: let go of the device without stopping it.
    listener.abort();
    if let Err(e) = client.disconnect().await {
        warn!(player_id, error = %e, "cast disconnect after session end failed");
    }
}

pub struct CastPlaybackManager {
    zones: HashMap<usize, RadioZoneState>,
    /// Session tasks of zones no longer in `zones` that may still be stopping their device.
    stopping: HashMap<usize, CastDone>,
    discovery_timeout: Duration,
    update_tx: mpsc::Sender<CastRemoteUpdate>,
    /// Number given to the next radio session.
    next_session: u64,
}

impl CastPlaybackManager {
    pub fn new(update_tx: mpsc::Sender<CastRemoteUpdate>) -> Self {
        Self {
            zones: HashMap::new(),
            stopping: HashMap::new(),
            discovery_timeout: Duration::from_secs(3),
            update_tx,
            next_session: 1,
        }
    }

    /// Audiopath of the station the zone's Cast radio session plays (or is starting).
    pub fn radio_audiopath(&self, player_id: usize) -> Option<String> {
        self.zones
            .get(&player_id)
            .map(|zone| zone.audiopath.clone())
    }

    /// Whether the zone's Cast radio session is still starting (no stream playing yet).
    pub fn is_starting(&self, player_id: usize) -> bool {
        self.zones
            .get(&player_id)
            .is_some_and(|zone| zone.resolved.is_none())
    }

    /// Whether the zone has a Cast radio session, playing or still starting.
    pub fn zone_is_radio(&self, player_id: usize) -> bool {
        self.zones.contains_key(&player_id)
    }

    /// Number of the zone's current radio session, if it has one.
    pub fn radio_session(&self, player_id: usize) -> Option<u64> {
        self.zones.get(&player_id).map(|zone| zone.session)
    }

    /// Remove zone state immediately; its session task disconnects Cast in the background.
    pub fn take_zone_on_session_end(&mut self, player_id: usize) -> bool {
        let Some(zone) = self.zones.remove(&player_id) else {
            return false;
        };
        // Dropping `zone.ops` ends the session task, which disconnects.
        self.stopping.insert(player_id, zone.done);
        true
    }

    /// Start `audiopath` on the zone's Cast device at `volume`, replacing any session the zone
    /// has. Returns at once: the session task waits for the zone's previous session to let go
    /// of the device, starts the station and reports `CastRemoteUpdate::Started`. Transport
    /// sent meanwhile is queued and runs once the station plays.
    pub fn start_radio(&mut self, player_id: Playerid, audiopath: &str, volume: u8) {
        self.stop_zone(player_id);
        let session = self.next_session;
        self.next_session += 1;
        let (ops_tx, ops_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = watch::channel(());
        let start = SessionStart {
            player_id: player_id.0,
            session,
            audiopath: audiopath.to_string(),
            volume,
            discovery_timeout: self.discovery_timeout,
            previous: self.stopping.remove(&player_id.0),
        };
        tokio::spawn(run_cast_session(
            start,
            ops_rx,
            self.update_tx.clone(),
            done_tx,
        ));
        self.zones.insert(
            player_id.0,
            RadioZoneState {
                audiopath: audiopath.to_string(),
                resolved: None,
                ops: ops_tx,
                done: CastDone(done_rx),
                session,
                mode: Mode::Play,
                volume,
                muted: false,
                local_volume_command_at: None,
                local_volume_command_level: None,
            },
        );
    }

    /// A session task reported its start. Returns `Ok(true)` when the zone's current session
    /// now plays, `Ok(false)` for a report of a replaced or stopped session, and `Err` when the
    /// current session failed to start (the zone's session is then removed).
    pub fn session_started(
        &mut self,
        player_id: usize,
        session: u64,
        result: std::result::Result<ResolvedRadioStream, String>,
    ) -> std::result::Result<bool, String> {
        if self.radio_session(player_id) != Some(session) {
            return Ok(false);
        }
        match result {
            Ok(resolved) => {
                if let Some(zone) = self.zones.get_mut(&player_id) {
                    zone.audiopath = resolved.audiopath.clone();
                    zone.resolved = Some(resolved);
                    // Late echoes of the device's level before the start are stale.
                    zone.local_volume_command_at = Some(std::time::Instant::now());
                    zone.local_volume_command_level = Some(zone.volume);
                }
                Ok(true)
            }
            Err(e) => {
                self.take_zone_on_session_end(player_id);
                Err(e)
            }
        }
    }

    pub fn player_state(
        &self,
        player_id: Playerid,
        zone_name: Option<&str>,
    ) -> Option<PlayerState> {
        let zone = self.zones.get(&player_id.0)?;
        Some(build_radio_player_state(
            player_id,
            zone_name,
            zone.resolved.as_ref()?,
            zone.mode.clone(),
            display_volume(zone.volume, zone.muted),
        ))
    }

    pub fn current_volume(&self, player_id: Playerid) -> Option<(u8, bool)> {
        self.zones.get(&player_id.0).map(|z| (z.volume, z.muted))
    }

    /// Returns true when a Cast receiver echo should be dropped (stale vs last local command).
    pub fn is_stale_volume_echo(&self, player_id: usize, level: u8) -> bool {
        let Some(zone) = self.zones.get(&player_id) else {
            return true;
        };
        if zone.resolved.is_none() {
            // Still starting: the device reports its old level until the startup volume lands.
            return true;
        }
        volume_echo_is_stale(
            zone.local_volume_command_at,
            zone.local_volume_command_level,
            level,
            LOCAL_VOLUME_ECHO_GUARD,
        )
    }

    pub fn clear_local_volume_guard(&mut self, player_id: usize) {
        if let Some(zone) = self.zones.get_mut(&player_id) {
            zone.local_volume_command_at = None;
            zone.local_volume_command_level = None;
        }
    }

    /// Clear the echo guard when Cast confirms the last local volume command.
    pub fn confirm_volume_echo(&mut self, player_id: usize, level: u8) {
        let should_clear = self
            .zones
            .get(&player_id)
            .and_then(|z| z.local_volume_command_level)
            .is_some_and(|expected| expected == level);
        if should_clear {
            self.clear_local_volume_guard(player_id);
        }
    }

    pub fn apply_remote_volume(&mut self, player_id: usize, level: u8, muted: bool) -> bool {
        let Some(zone) = self.zones.get_mut(&player_id) else {
            return false;
        };
        if zone.volume == level && zone.muted == muted {
            return false;
        }
        zone.volume = level;
        zone.muted = muted;
        true
    }

    pub fn apply_remote_mode(&mut self, player_id: usize, mode: Mode) -> bool {
        let Some(zone) = self.zones.get_mut(&player_id) else {
            return false;
        };
        // While starting, the device still reports what it played before.
        if zone.resolved.is_none() || zone.mode == mode {
            return false;
        }
        zone.mode = mode;
        true
    }

    /// Resume the zone's Cast radio (queued on its session task).
    pub fn transport_play(&mut self, player_id: Playerid) {
        if let Some(zone) = self.zones.get_mut(&player_id.0) {
            zone.mode = Mode::Play;
            let _ = zone.ops.send(CastOp::Play);
        }
    }

    /// Pause the zone's Cast radio (queued on its session task).
    pub fn transport_pause(&mut self, player_id: Playerid) {
        if let Some(zone) = self.zones.get_mut(&player_id.0) {
            zone.mode = Mode::Pause;
            let _ = zone.ops.send(CastOp::Pause);
        }
    }

    /// Set the zone's Cast volume (queued on its session task).
    pub fn transport_volume(&mut self, player_id: Playerid, level: u8) {
        if let Some(zone) = self.zones.get_mut(&player_id.0) {
            let level = level.min(100);
            zone.local_volume_command_at = Some(std::time::Instant::now());
            zone.local_volume_command_level = Some(level);
            zone.volume = level;
            zone.muted = false;
            let _ = zone.ops.send(CastOp::Volume(level));
        }
    }

    /// Stop the zone's Cast radio session, if it has one. Returns at once with what to wait on
    /// before using the device again.
    pub fn stop_zone(&mut self, player_id: Playerid) -> Option<CastDone> {
        let zone = self.zones.remove(&player_id.0)?;
        let _ = zone.ops.send(CastOp::Stop);
        self.stopping.insert(player_id.0, zone.done.clone());
        Some(zone.done)
    }
}

fn display_volume(stored: u8, muted: bool) -> f32 {
    if muted {
        0.0
    } else {
        stored as f32
    }
}

fn volume_echo_is_stale(
    local_at: Option<std::time::Instant>,
    local_level: Option<u8>,
    echo_level: u8,
    guard: Duration,
) -> bool {
    let Some(at) = local_at else {
        return false;
    };
    let Some(expected) = local_level else {
        return false;
    };
    if at.elapsed() > guard {
        return false;
    }
    echo_level != expected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_echo_is_stale_when_level_mismatches_within_guard() {
        let at = std::time::Instant::now();
        assert!(volume_echo_is_stale(
            Some(at),
            Some(58),
            60,
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn volume_echo_is_accepted_when_level_matches_within_guard() {
        let at = std::time::Instant::now();
        assert!(!volume_echo_is_stale(
            Some(at),
            Some(58),
            58,
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn volume_echo_is_accepted_after_guard_expires() {
        let at = std::time::Instant::now() - Duration::from_secs(3);
        assert!(!volume_echo_is_stale(
            Some(at),
            Some(58),
            60,
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn take_zone_on_session_end_returns_false_when_empty() {
        let (tx, _rx) = mpsc::channel(4);
        let mut manager = CastPlaybackManager::new(tx);
        assert!(!manager.take_zone_on_session_end(3));
    }

    /// Next `Started` report on the update channel.
    async fn next_started(
        rx: &mut mpsc::Receiver<CastRemoteUpdate>,
    ) -> (usize, u64, std::result::Result<ResolvedRadioStream, String>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let CastRemoteUpdate::Started {
                    player_id,
                    session,
                    result,
                } = rx.recv().await.expect("update channel open")
                {
                    return (player_id, session, result);
                }
            }
        })
        .await
        .expect("start reported")
    }

    fn sample_resolved() -> ResolvedRadioStream {
        ResolvedRadioStream {
            audiopath: "tunein:station:s6707".into(),
            stream_url: "http://example/stream".into(),
            content_type: "audio/mpeg".into(),
            title: "NPO 3FM".into(),
            cover_url: None,
            is_custom: false,
            quality: None,
        }
    }

    #[tokio::test]
    async fn start_radio_returns_at_once_and_reports_a_failed_start() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(3), "not a station", 35);
        // Starting: the zone is ours, with the startup volume, but nothing to show yet.
        assert!(manager.zone_is_radio(3));
        assert_eq!(manager.radio_audiopath(3).as_deref(), Some("not a station"));
        assert_eq!(manager.current_volume(Playerid(3)), Some((35, false)));
        assert!(manager.player_state(Playerid(3), None).is_none());

        let (player_id, session, result) = next_started(&mut rx).await;
        assert_eq!((player_id, Some(session)), (3, manager.radio_session(3)));
        assert!(result.is_err());
        assert!(manager.session_started(player_id, session, result).is_err());
        assert!(!manager.zone_is_radio(3));
    }

    #[tokio::test]
    async fn a_started_session_shows_the_resolved_station() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(2), "not a station", 40);
        let (_, session, _) = next_started(&mut rx).await;
        // As the session task reports a station that plays.
        assert_eq!(
            manager.session_started(2, session, Ok(sample_resolved())),
            Ok(true)
        );
        let state = manager.player_state(Playerid(2), Some("Kitchen")).unwrap();
        assert_eq!(state.title, "NPO 3FM");
        assert_eq!(state.mode, Mode::Play);
        assert_eq!(state.volume, 40.0);
        assert_eq!(
            manager.radio_audiopath(2).as_deref(),
            Some("tunein:station:s6707")
        );
    }

    #[tokio::test]
    async fn a_report_from_a_replaced_session_is_ignored() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(4), "not a station", 30);
        let first = manager.radio_session(4).unwrap();
        manager.start_radio(Playerid(4), "still not a station", 30);
        let second = manager.radio_session(4).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            manager.session_started(4, first, Ok(sample_resolved())),
            Ok(false)
        );
        // The replacing session is untouched.
        assert_eq!(manager.radio_session(4), Some(second));
        while next_started(&mut rx).await.1 != second {}
    }

    #[tokio::test]
    async fn device_reports_are_ignored_while_starting() {
        let (tx, _rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(9), "not a station", 30);
        assert!(manager.is_stale_volume_echo(9, 70));
        assert!(!manager.apply_remote_mode(9, Mode::Pause));
        let session = manager.radio_session(9).unwrap();
        manager
            .session_started(9, session, Ok(sample_resolved()))
            .unwrap();
        // Right after the start, only the startup level is believed.
        assert!(manager.is_stale_volume_echo(9, 70));
        assert!(!manager.is_stale_volume_echo(9, 30));
        assert!(manager.apply_remote_mode(9, Mode::Pause));
    }

    #[tokio::test]
    async fn transport_on_a_zone_updates_its_state_at_once() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(5), "not a station", 30);
        let (_, session, _) = next_started(&mut rx).await;
        manager
            .session_started(5, session, Ok(sample_resolved()))
            .unwrap();
        manager.transport_pause(Playerid(5));
        manager.transport_volume(Playerid(5), 120);
        assert_eq!(manager.current_volume(Playerid(5)), Some((100, false)));
        assert!(manager.is_stale_volume_echo(5, 30));
        assert!(!manager.is_stale_volume_echo(5, 100));
        assert!(!manager.apply_remote_mode(5, Mode::Pause));
        manager.transport_play(Playerid(5));
        assert!(manager.apply_remote_mode(5, Mode::Pause));
    }

    #[tokio::test]
    async fn stop_zone_returns_at_once_with_a_completion() {
        let (tx, _rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        assert!(manager.stop_zone(Playerid(6)).is_none());
        manager.start_radio(Playerid(6), "not a station", 30);
        let done = manager.stop_zone(Playerid(6)).expect("zone had a session");
        assert!(!manager.zone_is_radio(6));
        tokio::time::timeout(Duration::from_secs(5), done.wait())
            .await
            .expect("session task ends");
    }

    #[tokio::test]
    async fn a_session_waits_for_the_previous_one_on_its_device() {
        let (tx, mut rx) = mpsc::channel(8);
        let (previous_tx, previous_rx) = watch::channel(());
        let (_ops_tx, ops_rx) = mpsc::unbounded_channel();
        let (done_tx, _done_rx) = watch::channel(());
        tokio::spawn(run_cast_session(
            SessionStart {
                player_id: 7,
                session: 1,
                audiopath: "not a station".into(),
                volume: 30,
                discovery_timeout: Duration::from_millis(10),
                previous: Some(CastDone(previous_rx)),
            },
            ops_rx,
            tx,
            done_tx,
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            rx.try_recv().is_err(),
            "no start before the previous session is over"
        );
        drop(previous_tx);
        assert_eq!(next_started(&mut rx).await.0, 7);
    }

    #[tokio::test]
    async fn session_end_hands_the_device_to_the_next_start() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(8), "not a station", 30);
        assert!(manager.take_zone_on_session_end(8));
        assert!(manager.stopping.contains_key(&8));
        manager.start_radio(Playerid(8), "not a station", 30);
        assert!(!manager.stopping.contains_key(&8), "taken by the new start");
        assert_eq!(next_started(&mut rx).await.0, 8);
    }

    #[tokio::test]
    async fn a_start_stopped_before_it_connects_gives_up_without_reporting() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        // Resolves locally; the zone is stopped before the session task gets to connect.
        manager.start_radio(Playerid(10), "http://example.org/live.mp3", 30);
        assert!(manager.is_starting(10));
        let done = manager.stop_zone(Playerid(10)).unwrap();
        tokio::time::timeout(Duration::from_secs(5), done.wait())
            .await
            .expect("session task gives up");
        assert!(
            rx.try_recv().is_err(),
            "no start reported, no device touched"
        );
    }

    #[tokio::test]
    async fn a_replaced_start_gives_up_and_the_new_one_runs() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut manager = CastPlaybackManager::new(tx);
        manager.start_radio(Playerid(11), "http://example.org/a.mp3", 30);
        manager.start_radio(Playerid(11), "not a station", 30);
        let current = manager.radio_session(11).unwrap();
        let (_, session, result) = next_started(&mut rx).await;
        assert_eq!(session, current, "only the replacing session reports");
        assert!(result.is_err());
    }

    #[test]
    fn zone_is_radio_false_for_unknown_player() {
        let (tx, _rx) = mpsc::channel(4);
        let manager = CastPlaybackManager::new(tx);
        assert!(!manager.zone_is_radio(99));
    }
}
