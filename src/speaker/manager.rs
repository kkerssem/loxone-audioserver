//! Per-zone speaker polling and command routing.
//!
//! Each bound zone has its own task that polls the speaker and runs Loxone commands in order,
//! so a slow or unreachable speaker never blocks the coordinator or other zones.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::binding::ZoneSpeakerTarget;
use super::discovery::{browse_speakers, DiscoveredSpeaker};
use super::{
    connect_backend, SpeakerBackend, SpeakerCommand, SpeakerKind, SpeakerPower, SpeakerStatus,
};

/// Messages from background speaker tasks to the coordinator.
#[derive(Clone, Debug, PartialEq)]
pub enum SpeakerEvent {
    /// A zone's speaker reported a changed status.
    Status {
        player_id: usize,
        /// Boxed: a status is far larger than the other variants.
        status: Box<SpeakerStatus>,
    },
    /// A discovery pass found these speakers.
    Discovered(Vec<DiscoveredSpeaker>),
    /// The speaker could not play this Loxone radio audiopath (an HLS stream, a renderer that
    /// did not start it): the coordinator may play it through Cast instead.
    RadioFailed { player_id: usize, audiopath: String },
    /// The rows of the Qobuz album or playlist a zone's speaker now plays from
    /// ([`SpeakerStatus::list_path`]); no rows when it plays from none, or the list could not
    /// be read.
    Queue {
        player_id: usize,
        list_path: String,
        rows: Vec<serde_json::Value>,
    },
}

/// Rows asked per `getRows` request while reading a zone's list.
const LIST_PAGE: usize = 100;
/// Most rows of a list read into a zone's queue (a Qobuz playlist can hold thousands).
pub const LIST_MAX: usize = 1000;

/// All rows of a speaker list, up to [`LIST_MAX`].
async fn read_list(backend: &dyn SpeakerBackend, path: &str) -> Result<Vec<serde_json::Value>> {
    let mut rows = Vec::new();
    loop {
        let page = backend.browse(path, rows.len(), LIST_PAGE).await?;
        let read = page.rows.len();
        rows.extend(page.rows);
        // A full page may be followed by more even when `total` says otherwise (or is 0).
        let last_page = read < LIST_PAGE && rows.len() >= page.total;
        if read == 0 || last_page || rows.len() >= LIST_MAX {
            break;
        }
    }
    rows.truncate(LIST_MAX);
    Ok(rows)
}

#[derive(Clone, Copy, Debug)]
pub struct PollTiming {
    pub playing: Duration,
    pub idle: Duration,
    /// Poll interval right after a command, while the speaker settles (e.g. paused → playing).
    pub after_command: Duration,
    /// How long the fast `after_command` polling lasts.
    pub after_command_window: Duration,
    /// Budget for one whole poll or command. A backend call can be several HTTP requests in a
    /// row (each with its own shorter timeout), so this must exceed a single request's timeout.
    pub request_timeout: Duration,
    /// Consecutive failed polls before the zone is reported unreachable.
    pub failures_until_unreachable: u32,
    /// After a power-on command, how long to wait for the speaker to report it is on before
    /// running the next queued command (e.g. Play).
    pub wake_timeout: Duration,
}

/// Longest wait between polls of an unreachable speaker.
const MAX_UNREACHABLE_WAIT: Duration = Duration::from_secs(60);

/// While a speaker is unreachable, polls back off from the idle interval, doubling to
/// [`MAX_UNREACHABLE_WAIT`]. A command or a refresh still polls at once.
fn unreachable_wait(timing: &PollTiming, failures: u32) -> Option<Duration> {
    let over = failures.checked_sub(timing.failures_until_unreachable)?;
    let wait = timing.idle.saturating_mul(1 << over.min(8));
    Some(wait.min(MAX_UNREACHABLE_WAIT))
}

impl Default for PollTiming {
    fn default() -> Self {
        Self {
            playing: Duration::from_secs(1),
            idle: Duration::from_secs(5),
            after_command: Duration::from_millis(300),
            after_command_window: Duration::from_secs(4),
            request_timeout: Duration::from_secs(4),
            failures_until_unreachable: 3,
            wake_timeout: Duration::from_secs(10),
        }
    }
}

/// Builds the backend for a speaker kind at a host (`None`: that kind is not implemented).
pub type Connector =
    Arc<dyn Fn(SpeakerKind, &str) -> Option<Arc<dyn SpeakerBackend>> + Send + Sync>;

/// Queued commands per zone; Loxone sends a handful at most (e.g. volume steps).
const COMMAND_QUEUE: usize = 16;

/// State shared between the manager and a zone's task.
#[derive(Default)]
struct ZoneShared {
    last: Mutex<Option<SpeakerStatus>>,
    refresh: Notify,
    /// Last volume queued for the speaker and when: taken as current until polls catch up.
    commanded_volume: Mutex<Option<(u8, Instant)>>,
    /// The list ([`SpeakerStatus::list_path`]) the zone's queue is read from (empty: none).
    listed: Mutex<String>,
}

/// How long a queued volume counts as the speaker's volume. Speakers report a change a moment
/// late; a quick second step must not start from the old level and get lost.
pub(crate) const VOLUME_SETTLE: Duration = Duration::from_secs(3);

struct ZoneSpeaker {
    target: ZoneSpeakerTarget,
    shared: Arc<ZoneShared>,
    commands: mpsc::Sender<SpeakerCommand>,
    task: JoinHandle<()>,
    /// Same backend the zone task uses, for calls that need an answer (voice messages).
    backend: Arc<dyn SpeakerBackend>,
}

impl Drop for ZoneSpeaker {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct SpeakerManager {
    zones: HashMap<usize, ZoneSpeaker>,
    events: mpsc::Sender<SpeakerEvent>,
    connect: Connector,
    timing: PollTiming,
}

/// 0: on at its last poll; 1: standby or not polled yet; 2: unreachable.
fn power_rank(zone: &ZoneSpeaker) -> u8 {
    let last = zone
        .shared
        .last
        .lock()
        .ok()
        .and_then(|l| l.as_ref().map(|s| s.power));
    match last {
        Some(SpeakerPower::On) => 0,
        Some(SpeakerPower::Unreachable) => 2,
        _ => 1,
    }
}

impl SpeakerManager {
    pub fn new(events: mpsc::Sender<SpeakerEvent>) -> Self {
        Self::with_connector(events, Arc::new(connect_backend), PollTiming::default())
    }

    pub(crate) fn with_connector(
        events: mpsc::Sender<SpeakerEvent>,
        connect: Connector,
        timing: PollTiming,
    ) -> Self {
        Self {
            zones: HashMap::new(),
            events,
            connect,
            timing,
        }
    }

    pub fn is_bound(&self, player_id: usize) -> bool {
        self.zones.contains_key(&player_id)
    }

    /// The zone's speaker backend, for calls outside the zone's command queue.
    pub fn backend(&self, player_id: usize) -> Option<Arc<dyn SpeakerBackend>> {
        self.zones.get(&player_id).map(|z| Arc::clone(&z.backend))
    }

    /// [`last_status`](Self::last_status) with the volume just queued (if within
    /// [`VOLUME_SETTLE`]), for resolving the next command against.
    pub fn status_for_commands(&self, player_id: usize) -> Option<SpeakerStatus> {
        let zone = self.zones.get(&player_id)?;
        let mut status = zone.shared.last.lock().ok()?.clone()?;
        let commanded = *zone.shared.commanded_volume.lock().ok()?;
        if let Some((level, at)) = commanded {
            if at.elapsed() < VOLUME_SETTLE {
                status.volume = level;
                status.muted = status.muted && level == 0;
            }
        }
        Some(status)
    }

    #[cfg(test)]
    pub fn last_status(&self, player_id: usize) -> Option<SpeakerStatus> {
        self.zones
            .get(&player_id)
            .and_then(|z| z.shared.last.lock().ok().and_then(|g| g.clone()))
    }

    /// Bind zones to `targets`: start polling new or changed bindings, stop removed ones.
    /// Kinds without a backend implementation are skipped.
    pub fn sync(&mut self, targets: &[ZoneSpeakerTarget]) {
        let wanted: HashMap<usize, &ZoneSpeakerTarget> =
            targets.iter().map(|t| (t.player_id, t)).collect();
        let events = &self.events;
        self.zones.retain(|player_id, zone| {
            let keep = wanted.get(player_id).is_some_and(|t| **t == zone.target);
            if !keep {
                info!(player_id, speaker_id = %zone.target.speaker_id, "speaker unbound from zone");
                // The queue was this speaker's list: clear it.
                let _ = events.try_send(SpeakerEvent::Queue {
                    player_id: *player_id,
                    list_path: String::new(),
                    rows: Vec::new(),
                });
            }
            keep
        });
        for target in targets {
            if self.zones.contains_key(&target.player_id) {
                continue;
            }
            match (self.connect)(target.kind, &target.host) {
                Some(backend) => self.bind(target.clone(), backend),
                None => debug!(
                    player_id = target.player_id,
                    speaker_id = %target.speaker_id,
                    kind = target.kind.as_str(),
                    "no backend for speaker kind yet"
                ),
            }
        }
    }

    fn bind(&mut self, target: ZoneSpeakerTarget, backend: Arc<dyn SpeakerBackend>) {
        info!(
            player_id = target.player_id,
            speaker_id = %target.speaker_id,
            kind = target.kind.as_str(),
            host = %target.host,
            "speaker bound to zone"
        );
        let shared = Arc::new(ZoneShared::default());
        let (commands, command_rx) = mpsc::channel(COMMAND_QUEUE);
        let task = tokio::spawn(
            ZoneTask {
                player_id: target.player_id,
                backend: Arc::clone(&backend),
                shared: Arc::clone(&shared),
                events: self.events.clone(),
                timing: self.timing,
                failures: 0,
                fast_until: None,
            }
            .run(command_rx),
        );
        self.zones.insert(
            target.player_id,
            ZoneSpeaker {
                target,
                shared,
                commands,
                task,
                backend,
            },
        );
    }

    /// Queue a command for the zone's speaker. Commands run in order on the zone's own task,
    /// which logs failures; this only fails when no speaker is bound or the queue is full.
    pub fn command(&self, player_id: usize, command: SpeakerCommand) -> Result<()> {
        let zone = self
            .zones
            .get(&player_id)
            .with_context(|| format!("no speaker bound to zone {player_id}"))?;
        let volume = match command {
            SpeakerCommand::SetVolume(level) => Some(level),
            _ => None,
        };
        zone.commands
            .try_send(command)
            .map_err(|e| anyhow!("speaker command queue for zone {player_id}: {e}"))?;
        if let Some(level) = volume {
            if let Ok(mut commanded) = zone.shared.commanded_volume.lock() {
                *commanded = Some((level, Instant::now()));
            }
        }
        Ok(())
    }

    /// Queue `commands` for the zone's speaker once `after` resolves, in the background (for
    /// example once a Cast session on the same device has let go of it). Fails at once when no
    /// speaker is bound to the zone.
    pub fn command_after(
        &self,
        player_id: usize,
        commands: Vec<SpeakerCommand>,
        after: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let zone = self
            .zones
            .get(&player_id)
            .with_context(|| format!("no speaker bound to zone {player_id}"))?;
        let sender = zone.commands.clone();
        let shared = Arc::clone(&zone.shared);
        tokio::spawn(async move {
            after.await;
            for command in commands {
                let volume = match command {
                    SpeakerCommand::SetVolume(level) => Some(level),
                    _ => None,
                };
                if sender.send(command).await.is_err() {
                    debug!(player_id, "speaker command dropped: zone unbound meanwhile");
                    return;
                }
                if let Some(level) = volume {
                    if let Ok(mut commanded) = shared.commanded_volume.lock() {
                        *commanded = Some((level, Instant::now()));
                    }
                }
            }
        });
        Ok(())
    }

    /// Backend of a bound speaker whose kind matches, for calls not tied to a zone (browsing a
    /// music service), with its `speaker_id`. Speakers not known to be unreachable come first;
    /// among those, a `preferred` kind, whatever its power (keeps one kind in use while it
    /// answers, for browsing whose folder ids only that kind understands); then one whose
    /// last poll found it on; the lowest zone id among equals.
    pub fn first_speaker_preferring(
        &self,
        matches: impl Fn(SpeakerKind) -> bool,
        preferred: impl Fn(SpeakerKind) -> bool,
    ) -> Option<(String, Arc<dyn SpeakerBackend>)> {
        self.zones
            .iter()
            .filter(|(_, zone)| matches(zone.target.kind))
            .min_by_key(|(player_id, zone)| {
                let rank = power_rank(zone);
                (rank == 2, !preferred(zone.target.kind), rank, **player_id)
            })
            .map(|(_, zone)| (zone.target.speaker_id.clone(), Arc::clone(&zone.backend)))
    }

    /// Backend of a bound speaker whose kind matches and that is not known to be unreachable
    /// (one that is on first, then the lowest zone id), for a call that should not wait on a
    /// speaker that is gone.
    pub fn first_reachable_speaker(
        &self,
        matches: impl Fn(SpeakerKind) -> bool,
    ) -> Option<Arc<dyn SpeakerBackend>> {
        self.zones
            .iter()
            .filter(|(_, zone)| matches(zone.target.kind))
            .map(|(player_id, zone)| (power_rank(zone), *player_id, zone))
            .filter(|(rank, _, _)| *rank < 2)
            .min_by_key(|(rank, player_id, _)| (*rank, *player_id))
            .map(|(_, _, zone)| Arc::clone(&zone.backend))
    }

    /// Backend of the bound speaker `speaker_id`, when its kind matches and it is not known
    /// to be unreachable.
    pub fn backend_of_speaker(
        &self,
        speaker_id: &str,
        matches: impl Fn(SpeakerKind) -> bool,
    ) -> Option<Arc<dyn SpeakerBackend>> {
        self.zones
            .values()
            .filter(|zone| zone.target.speaker_id == speaker_id && matches(zone.target.kind))
            .find(|zone| power_rank(zone) < 2)
            .map(|zone| Arc::clone(&zone.backend))
    }

    /// Speaker API of the bound speaker `speaker_id`, if a zone uses it.
    pub fn kind_of_speaker(&self, speaker_id: &str) -> Option<SpeakerKind> {
        self.zones
            .values()
            .find(|zone| zone.target.speaker_id == speaker_id)
            .map(|zone| zone.target.kind)
    }

    /// Speaker API of the zone's bound speaker.
    pub fn kind(&self, player_id: usize) -> Option<SpeakerKind> {
        self.zones.get(&player_id).map(|z| z.target.kind)
    }

    /// Forget the zone's last reported status and poll now, so its current status is
    /// published again — e.g. after a Cast radio session that owned the zone has ended.
    /// Whether a [`SpeakerEvent::Queue`] for `list_path` is still the zone's list: rows read
    /// for a list the speaker has left since are stale. An unbound zone takes only a clear.
    pub fn is_listed(&self, player_id: usize, list_path: &str) -> bool {
        match self.zones.get(&player_id) {
            Some(zone) => zone
                .shared
                .listed
                .lock()
                .is_ok_and(|listed| *listed == list_path),
            None => list_path.is_empty(),
        }
    }

    pub fn refresh(&self, player_id: usize) {
        if let Some(zone) = self.zones.get(&player_id) {
            if let Ok(mut last) = zone.shared.last.lock() {
                *last = None;
            }
            zone.shared.refresh.notify_one();
        }
    }
}

/// One bound zone: polls its speaker and runs its queued commands, one at a time.
struct ZoneTask {
    player_id: usize,
    backend: Arc<dyn SpeakerBackend>,
    shared: Arc<ZoneShared>,
    events: mpsc::Sender<SpeakerEvent>,
    timing: PollTiming,
    failures: u32,
    fast_until: Option<Instant>,
}

/// Volume steps already waiting behind `command` replace it: only the last level matters, and
/// sending each step to a slow speaker (a KEF LSX takes a new connection per write) made quick
/// button presses lag by seconds. Returns the command to run and the first queued command
/// that is not a volume step, which keeps its place and runs next.
fn merge_volume_steps(
    command: SpeakerCommand,
    commands: &mut mpsc::Receiver<SpeakerCommand>,
) -> (SpeakerCommand, Option<SpeakerCommand>) {
    if !matches!(command, SpeakerCommand::SetVolume(_)) {
        return (command, None);
    }
    let mut latest = command;
    while let Ok(next) = commands.try_recv() {
        match next {
            SpeakerCommand::SetVolume(_) => latest = next,
            other => return (latest, Some(other)),
        }
    }
    (latest, None)
}

impl ZoneTask {
    async fn run(mut self, mut commands: mpsc::Receiver<SpeakerCommand>) {
        let shared = Arc::clone(&self.shared);
        let mut poll = true;
        // A command taken from the queue while merging volume steps, run next.
        let mut queued: Option<SpeakerCommand> = None;
        loop {
            if poll && !self.poll().await {
                return;
            }
            poll = true;
            let command = match queued.take() {
                Some(command) => Some(command),
                None => tokio::select! {
                    _ = tokio::time::sleep(self.next_wait()) => None,
                    _ = shared.refresh.notified() => None,
                    command = commands.recv() => match command {
                        Some(command) => Some(command),
                        None => return,
                    },
                },
            };
            if let Some(command) = command {
                let (command, next) = merge_volume_steps(command, &mut commands);
                queued = next;
                // A volume change or seek polls once itself; no second poll right after.
                poll = !self.execute(command).await;
            }
        }
    }

    /// Poll once and report a changed status. Returns `false` when the coordinator is gone.
    async fn poll(&mut self) -> bool {
        let polled = tokio::time::timeout(self.timing.request_timeout, self.backend.status()).await;
        let player_id = self.player_id;
        let status = match polled {
            Ok(Ok(status)) => {
                self.failures = 0;
                status
            }
            failed => {
                self.failures += 1;
                match failed {
                    Ok(Err(e)) => {
                        debug!(player_id, failures = self.failures, error = %e, "speaker poll failed")
                    }
                    _ => debug!(
                        player_id,
                        failures = self.failures,
                        "speaker poll timed out"
                    ),
                }
                if self.failures < self.timing.failures_until_unreachable {
                    return true;
                }
                if self.failures == self.timing.failures_until_unreachable {
                    warn!(player_id, "speaker unreachable");
                }
                // Keep reporting unreachable; the change check below sends it once (and again
                // after a refresh).
                SpeakerStatus::unreachable()
            }
        };
        self.watch_list(&status);
        let changed = {
            let mut last = self.shared.last.lock().expect("speaker status lock");
            let changed = last.as_ref() != Some(&status);
            *last = Some(status.clone());
            changed
        };
        !changed
            || self
                .events
                .send(SpeakerEvent::Status {
                    player_id,
                    status: Box::new(status),
                })
                .await
                .is_ok()
    }

    /// When the speaker starts playing from another list (or from none), read its rows in the
    /// background and report them as [`SpeakerEvent::Queue`]: a KEF fetches a page from
    /// airable's servers, which takes seconds, so polls do not wait for it.
    fn watch_list(&mut self, status: &SpeakerStatus) {
        // A dropout keeps the queue: it would empty and be read again when the speaker answers.
        if status.power == SpeakerPower::Unreachable {
            return;
        }
        {
            let mut listed = self.shared.listed.lock().expect("speaker list lock");
            if *listed == status.list_path {
                return;
            }
            listed.clone_from(&status.list_path);
        }
        let backend = Arc::clone(&self.backend);
        let events = self.events.clone();
        let player_id = self.player_id;
        let list_path = status.list_path.clone();
        tokio::spawn(async move {
            let rows = if list_path.is_empty() {
                Vec::new()
            } else {
                read_list(backend.as_ref(), &list_path)
                    .await
                    .unwrap_or_else(|e| {
                        warn!(player_id, list_path = %list_path, error = %e, "speaker list not read");
                        Vec::new()
                    })
            };
            let _ = events
                .send(SpeakerEvent::Queue {
                    player_id,
                    list_path,
                    rows,
                })
                .await;
        });
    }

    /// Run a command; returns whether it already polled the speaker afterwards.
    async fn execute(&mut self, command: SpeakerCommand) -> bool {
        // A backend may need longer than a poll (e.g. a speaker whose server stalls); cancelling
        // a command early can leave it half done on the speaker.
        let timeout = self
            .backend
            .command_timeout()
            .map_or(self.timing.request_timeout, |t| {
                t.max(self.timing.request_timeout)
            });
        let result = tokio::time::timeout(timeout, self.backend.run(command.clone()))
            .await
            .map_err(|_| anyhow!("timed out"))
            .and_then(|r| r);
        if result.is_err() && matches!(command, SpeakerCommand::SetVolume(_)) {
            // Not applied: the next step must start from what the speaker reports.
            if let Ok(mut commanded) = self.shared.commanded_volume.lock() {
                *commanded = None;
            }
        }
        match result {
            Err(e) => {
                warn!(player_id = self.player_id, ?command, error = %e, "speaker command failed");
                if let Some(audiopath) = command.radio_audiopath() {
                    let _ = self
                        .events
                        .send(SpeakerEvent::RadioFailed {
                            player_id: self.player_id,
                            audiopath: audiopath.to_string(),
                        })
                        .await;
                }
                false
            }
            // A volume change or seek needs no settle polling (a slider drag would otherwise
            // keep the speaker busy); one re-poll shows the new level or position.
            Ok(())
                if matches!(
                    command,
                    SpeakerCommand::SetVolume(_) | SpeakerCommand::Seek(_)
                ) =>
            {
                self.poll().await;
                true
            }
            // A skip changes the track or restarts it: show the new position at once, then
            // poll fast for the rest (cover, duration).
            Ok(()) if matches!(command, SpeakerCommand::Skip(_)) => {
                self.fast_until = Some(Instant::now() + self.timing.after_command_window);
                self.poll().await;
                true
            }
            Ok(()) => {
                // Play / pause / power: the speaker reports the new state a moment late.
                self.fast_until = Some(Instant::now() + self.timing.after_command_window);
                if command == SpeakerCommand::Power(true) {
                    self.wait_until_on().await;
                }
                false
            }
        }
    }

    /// After power-on, poll until the speaker reports it is on (or `wake_timeout` passes), so
    /// a following Play is not sent to a speaker that is still waking up.
    async fn wait_until_on(&mut self) {
        let deadline = Instant::now() + self.timing.wake_timeout;
        while Instant::now() < deadline {
            if !self.poll().await || self.last_power() == Some(SpeakerPower::On) {
                return;
            }
            tokio::time::sleep(self.timing.after_command).await;
        }
        debug!(
            player_id = self.player_id,
            "speaker not on after wake timeout"
        );
    }

    fn last_power(&self) -> Option<SpeakerPower> {
        self.shared.last.lock().ok()?.as_ref().map(|s| s.power)
    }

    fn next_wait(&self) -> Duration {
        // Right after a command (e.g. a power-on), poll fast even if the speaker was away.
        let settling = self.fast_until.is_some_and(|until| Instant::now() < until);
        if !settling {
            if let Some(wait) = unreachable_wait(&self.timing, self.failures) {
                return wait;
            }
        }
        let playing = self
            .shared
            .last
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(SpeakerStatus::is_playing))
            .unwrap_or(false);
        if settling {
            self.timing.after_command
        } else if playing {
            self.timing.playing
        } else {
            self.timing.idle
        }
    }
}

/// Browse for speakers every `interval` and report each successful pass. A failed browse is
/// logged and reports nothing, so known speakers are never dropped because of it.
pub fn spawn_discovery(events: mpsc::Sender<SpeakerEvent>, interval: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut previous: Vec<DiscoveredSpeaker> = Vec::new();
        loop {
            match browse_speakers(Duration::from_secs(3)).await {
                Ok(found) => {
                    for speaker in found.iter().filter(|s| !previous.contains(s)) {
                        info!(
                            speaker_id = %speaker.id,
                            kind = speaker.kind.as_str(),
                            name = %speaker.name,
                            host = %speaker.host,
                            "speaker discovered"
                        );
                    }
                    if found != previous {
                        previous = found.clone();
                        if events.send(SpeakerEvent::Discovered(found)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => warn!(error = %e, "speaker discovery failed"),
            }
            tokio::time::sleep(interval).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::fake::{self, FakeSpeaker};
    use super::super::SpeakerPower;
    use super::*;
    use crate::player_state::Mode;

    #[test]
    fn an_unreachable_speaker_is_polled_less_and_less_often() {
        let timing = PollTiming::default();
        assert_eq!(unreachable_wait(&timing, 0), None);
        assert_eq!(unreachable_wait(&timing, 2), None);
        assert_eq!(unreachable_wait(&timing, 3), Some(timing.idle));
        assert_eq!(unreachable_wait(&timing, 4), Some(timing.idle * 2));
        assert_eq!(unreachable_wait(&timing, 6), Some(timing.idle * 8));
        assert_eq!(unreachable_wait(&timing, 7), Some(MAX_UNREACHABLE_WAIT));
        assert_eq!(unreachable_wait(&timing, 400), Some(MAX_UNREACHABLE_WAIT));
    }

    fn fast() -> PollTiming {
        PollTiming {
            playing: Duration::from_millis(20),
            idle: Duration::from_millis(20),
            after_command: Duration::from_millis(20),
            after_command_window: Duration::from_millis(100),
            request_timeout: Duration::from_millis(200),
            failures_until_unreachable: 2,
            wake_timeout: Duration::from_secs(2),
        }
    }

    fn target(player_id: usize, id: &str) -> ZoneSpeakerTarget {
        ZoneSpeakerTarget {
            player_id,
            speaker_id: id.into(),
            kind: SpeakerKind::KefStream800,
            host: "10.0.0.1".into(),
        }
    }

    fn manager_with(
        fake: &Arc<FakeSpeaker>,
        timing: PollTiming,
    ) -> (SpeakerManager, mpsc::Receiver<SpeakerEvent>) {
        let (tx, rx) = mpsc::channel(32);
        (
            SpeakerManager::with_connector(tx, fake::connector(fake), timing),
            rx,
        )
    }

    async fn next_status(rx: &mut mpsc::Receiver<SpeakerEvent>) -> SpeakerStatus {
        match tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("speaker event")
            .expect("channel open")
        {
            SpeakerEvent::Status { status, .. } => *status,
            other => panic!("unexpected {other:?}"),
        }
    }

    async fn status_matching(
        rx: &mut mpsc::Receiver<SpeakerEvent>,
        wanted: impl Fn(&SpeakerStatus) -> bool,
    ) -> SpeakerStatus {
        loop {
            let status = next_status(rx).await;
            if wanted(&status) {
                return status;
            }
        }
    }

    #[tokio::test]
    async fn the_zone_free_backend_prefers_a_speaker_that_is_on() {
        let asleep = FakeSpeaker::with_status(SpeakerStatus {
            power: SpeakerPower::Standby,
            ..Default::default()
        });
        let awake = FakeSpeaker::with_status(SpeakerStatus::default());
        let (tx, mut rx) = mpsc::channel(32);
        let (a, b) = (Arc::clone(&asleep), Arc::clone(&awake));
        let connector: Connector = Arc::new(move |_, host: &str| {
            let fake = if host == "asleep" { &a } else { &b };
            Some(Arc::clone(fake) as Arc<dyn SpeakerBackend>)
        });
        let mut manager = SpeakerManager::with_connector(tx, connector, fast());
        let naim = |player_id, host: &str| ZoneSpeakerTarget {
            player_id,
            speaker_id: host.into(),
            kind: SpeakerKind::NaimStream800,
            host: host.into(),
        };
        manager.sync(&[naim(1, "asleep"), naim(2, "awake")]);
        next_status(&mut rx).await;
        next_status(&mut rx).await;

        let backend = manager
            .first_speaker_preferring(SpeakerKind::browses_qobuz, |_| true)
            .unwrap()
            .1;
        backend.status().await.unwrap();
        assert!(Arc::ptr_eq(
            &backend,
            &(Arc::clone(&awake) as Arc<dyn SpeakerBackend>)
        ));
        assert!(manager
            .first_speaker_preferring(|_| false, |_| true)
            .is_none());
    }

    #[tokio::test]
    async fn quick_volume_presses_reach_a_slow_speaker_as_one_step() {
        let fake = FakeSpeaker::with_status(SpeakerStatus::default());
        *fake.volume_delay.lock().unwrap() = Duration::from_millis(150);
        let (tx, mut rx) = mpsc::channel(32);
        let mut manager = SpeakerManager::with_connector(tx, fake::connector(&fake), fast());
        manager.sync(&[target(1, "lsx")]);
        next_status(&mut rx).await;

        // Five presses while the first is still being sent.
        for level in 21..=25 {
            manager
                .command(1, SpeakerCommand::SetVolume(level))
                .unwrap();
        }
        status_matching(&mut rx, |s| s.volume == 25).await;
        // The presses waiting in the queue are sent as one: all five at once, or the first
        // and then the rest, depending on when the zone task takes the first.
        let sent = fake.commands();
        assert_eq!(sent.last(), Some(&SpeakerCommand::SetVolume(25)));
        assert!(sent.len() <= 2, "{sent:?}");
    }

    #[tokio::test]
    async fn a_radio_station_the_speaker_cannot_play_is_reported() {
        let fake = FakeSpeaker::with_status(SpeakerStatus::default());
        *fake.fail_commands.lock().unwrap() = true;
        let (tx, mut rx) = mpsc::channel(32);
        let mut manager = SpeakerManager::with_connector(tx, fake::connector(&fake), fast());
        manager.sync(&[target(1, "muso")]);
        next_status(&mut rx).await;

        // A failed pause is not a radio play: nothing to fall back to.
        manager.command(1, SpeakerCommand::Pause).unwrap();
        let media = serde_json::json!({ "audiopath": "tunein:station:s1" });
        manager
            .command(1, SpeakerCommand::PlayStation(Arc::new(media)))
            .unwrap();
        let failed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match rx.recv().await.unwrap() {
                    SpeakerEvent::RadioFailed {
                        player_id,
                        audiopath,
                    } => break (player_id, audiopath),
                    _ => continue,
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(failed, (1, "tunein:station:s1".to_string()));
    }

    #[test]
    fn queued_volume_steps_merge_into_the_last() {
        let (tx, mut rx) = mpsc::channel(16);
        for command in [
            SpeakerCommand::SetVolume(11),
            SpeakerCommand::SetVolume(12),
            SpeakerCommand::Play,
            SpeakerCommand::SetVolume(13),
        ] {
            tx.try_send(command).unwrap();
        }
        // Steps 10..12 become 12; Play keeps its place after it.
        let (run, next) = merge_volume_steps(SpeakerCommand::SetVolume(10), &mut rx);
        assert_eq!(run, SpeakerCommand::SetVolume(12));
        assert_eq!(next, Some(SpeakerCommand::Play));
        // The step after Play is not merged into anything before it.
        assert_eq!(rx.try_recv().unwrap(), SpeakerCommand::SetVolume(13));

        // Other commands are never merged.
        tx.try_send(SpeakerCommand::SetVolume(20)).unwrap();
        let (run, next) = merge_volume_steps(SpeakerCommand::Pause, &mut rx);
        assert_eq!((run, next), (SpeakerCommand::Pause, None));
        assert_eq!(rx.try_recv().unwrap(), SpeakerCommand::SetVolume(20));
    }

    #[tokio::test]
    async fn a_speaker_that_is_gone_is_not_reachable() {
        let status = |power| SpeakerStatus {
            power,
            ..Default::default()
        };
        let kef_gone = FakeSpeaker::with_status(status(SpeakerPower::Unreachable));
        let kef_asleep = FakeSpeaker::with_status(status(SpeakerPower::Standby));
        let (tx, mut rx) = mpsc::channel(32);
        let (gone, asleep) = (Arc::clone(&kef_gone), Arc::clone(&kef_asleep));
        let connector: Connector = Arc::new(move |_, host: &str| {
            let fake = if host == "gone" { &gone } else { &asleep };
            Some(Arc::clone(fake) as Arc<dyn SpeakerBackend>)
        });
        let mut manager = SpeakerManager::with_connector(tx, connector, fast());
        let kef = |player_id, host: &str| ZoneSpeakerTarget {
            player_id,
            speaker_id: host.into(),
            kind: SpeakerKind::KefStream800,
            host: host.into(),
        };
        let is_kef = |kind| kind == SpeakerKind::KefStream800;

        // Only a KEF that is gone: none.
        manager.sync(&[kef(1, "gone")]);
        status_matching(&mut rx, |s| s.power == SpeakerPower::Unreachable).await;
        assert!(manager.first_reachable_speaker(is_kef).is_none());

        // A sleeping KEF in a later zone answers instead.
        manager.sync(&[kef(1, "gone"), kef(2, "asleep")]);
        status_matching(&mut rx, |s| s.power == SpeakerPower::Standby).await;
        let backend = manager.first_reachable_speaker(is_kef).unwrap();
        assert!(Arc::ptr_eq(
            &backend,
            &(Arc::clone(&kef_asleep) as Arc<dyn SpeakerBackend>)
        ));
        assert!(manager.first_reachable_speaker(|_| false).is_none());
    }

    #[tokio::test]
    async fn browsing_keeps_to_a_naim_while_it_answers() {
        let status = |power| SpeakerStatus {
            power,
            ..Default::default()
        };
        let naim_asleep = FakeSpeaker::with_status(status(SpeakerPower::Standby));
        let kef_on = FakeSpeaker::with_status(status(SpeakerPower::On));
        let naim_gone = FakeSpeaker::with_status(status(SpeakerPower::Unreachable));
        let (tx, mut rx) = mpsc::channel(32);
        let fakes = [
            ("naim-asleep", Arc::clone(&naim_asleep)),
            ("kef-on", Arc::clone(&kef_on)),
            ("naim-gone", Arc::clone(&naim_gone)),
        ];
        let connector: Connector = Arc::new(move |_, host: &str| {
            fakes
                .iter()
                .find(|(name, _)| *name == host)
                .map(|(_, fake)| Arc::clone(fake) as Arc<dyn SpeakerBackend>)
        });
        let mut manager = SpeakerManager::with_connector(tx, connector, fast());
        let target = |player_id, host: &str, kind| ZoneSpeakerTarget {
            player_id,
            speaker_id: host.into(),
            kind,
            host: host.into(),
        };
        let is_naim = |kind| kind == SpeakerKind::NaimStream800;
        let pick = |manager: &SpeakerManager| {
            manager
                .first_speaker_preferring(SpeakerKind::browses_qobuz, is_naim)
                .unwrap()
                .1
        };
        let same = |a: Arc<dyn SpeakerBackend>, b: &Arc<FakeSpeaker>| {
            Arc::ptr_eq(&a, &(Arc::clone(b) as Arc<dyn SpeakerBackend>))
        };

        // A sleeping Naim still wins over a KEF that is on.
        manager.sync(&[
            target(1, "kef-on", SpeakerKind::KefStream800),
            target(2, "naim-asleep", SpeakerKind::NaimStream800),
        ]);
        next_status(&mut rx).await;
        next_status(&mut rx).await;
        assert!(same(pick(&manager), &naim_asleep));

        // A Naim that does not answer does not.
        manager.sync(&[
            target(1, "kef-on", SpeakerKind::KefStream800),
            target(2, "naim-gone", SpeakerKind::NaimStream800),
        ]);
        // Rebinding zone 2 clears its queue first.
        assert_eq!(next_queue(&mut rx).await, (String::new(), 0));
        next_status(&mut rx).await;
        assert!(same(pick(&manager), &kef_on));
    }

    #[tokio::test]
    async fn a_seek_reports_the_new_position() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            duration_s: 240,
            position_s: 10,
            ..Default::default()
        });
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "naim")]);
        next_status(&mut rx).await;

        manager.command(3, SpeakerCommand::Seek(95)).unwrap();
        status_matching(&mut rx, |s| s.position_s == 95).await;
        assert_eq!(fake.commands(), vec![SpeakerCommand::Seek(95)]);
    }

    #[tokio::test]
    async fn a_skip_reports_the_new_position_at_once() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            duration_s: 240,
            position_s: 80,
            ..Default::default()
        });
        // Slow polling: only the poll right after the skip can report it in time.
        let timing = PollTiming {
            playing: Duration::from_secs(60),
            idle: Duration::from_secs(60),
            ..fast()
        };
        let (mut manager, mut rx) = manager_with(&fake, timing);
        manager.sync(&[target(3, "naim")]);
        next_status(&mut rx).await;

        fake.status.lock().unwrap().position_s = 0;
        manager.command(3, SpeakerCommand::Skip(false)).unwrap();
        status_matching(&mut rx, |s| s.position_s == 0).await;
        assert_eq!(fake.commands(), vec![SpeakerCommand::Skip(false)]);
    }

    /// The next queue event, skipping status reports.
    async fn next_queue(rx: &mut mpsc::Receiver<SpeakerEvent>) -> (String, usize) {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("speaker event")
                .expect("channel open");
            if let SpeakerEvent::Queue {
                list_path, rows, ..
            } = event
            {
                return (list_path, rows.len());
            }
        }
    }

    #[tokio::test]
    async fn a_new_list_is_read_in_pages_and_reported_once() {
        let list = "qobuz:/playlist?id=7";
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            list_path: list.into(),
            ..Default::default()
        });
        let rows: Vec<_> = (0..LIST_PAGE + 5)
            .map(|i| serde_json::json!({"type": "audio", "path": format!("qobuz:/track?id={i}")}))
            .collect();
        fake.folders.lock().unwrap().insert(
            list.into(),
            super::super::ServiceRows {
                total: rows.len(),
                rows,
            },
        );
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "naim")]);
        assert_eq!(next_queue(&mut rx).await, (list.to_string(), LIST_PAGE + 5));

        // Playing from no list clears the queue; a list that cannot be read reports none.
        fake.status.lock().unwrap().list_path = String::new();
        assert_eq!(next_queue(&mut rx).await, (String::new(), 0));
        fake.status.lock().unwrap().list_path = "qobuz:/album?id=missing".into();
        assert_eq!(
            next_queue(&mut rx).await,
            ("qobuz:/album?id=missing".to_string(), 0)
        );
        // Rows read for a list the speaker has left are stale.
        assert!(manager.is_listed(3, "qobuz:/album?id=missing"));
        assert!(!manager.is_listed(3, list));

        // Unbinding clears the queue; an unbound zone takes only a clear.
        manager.sync(&[]);
        assert_eq!(next_queue(&mut rx).await, (String::new(), 0));
        assert!(manager.is_listed(3, ""));
        assert!(!manager.is_listed(3, list));
    }

    #[tokio::test]
    async fn a_dropout_keeps_the_queue() {
        let list = "qobuz:/playlist?id=9";
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            list_path: list.into(),
            ..Default::default()
        });
        fake.folders.lock().unwrap().insert(
            list.into(),
            super::super::ServiceRows {
                total: 1,
                rows: vec![serde_json::json!({"type": "audio", "path": "qobuz:/track?id=1"})],
            },
        );
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "naim")]);
        assert_eq!(next_queue(&mut rx).await, (list.to_string(), 1));

        *fake.fail.lock().unwrap() = true;
        status_matching(&mut rx, |s| s.power == SpeakerPower::Unreachable).await;
        assert!(manager.is_listed(3, list));
        *fake.fail.lock().unwrap() = false;
        status_matching(&mut rx, |s| s.power != SpeakerPower::Unreachable).await;
        // No clear and no second read once it answers again.
        let quiet = tokio::time::timeout(Duration::from_millis(200), next_queue(&mut rx)).await;
        assert!(quiet.is_err(), "queue reported again: {quiet:?}");
    }

    #[tokio::test]
    async fn a_list_without_a_total_is_read_until_a_short_page() {
        let list = "qobuz:/album?id=8";
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            list_path: list.into(),
            ..Default::default()
        });
        let rows: Vec<_> = (0..LIST_PAGE + 5)
            .map(|i| serde_json::json!({"type": "audio", "path": format!("qobuz:/track?id={i}")}))
            .collect();
        fake.folders
            .lock()
            .unwrap()
            .insert(list.into(), super::super::ServiceRows { total: 0, rows });
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "naim")]);
        assert_eq!(next_queue(&mut rx).await, (list.to_string(), LIST_PAGE + 5));
    }

    #[tokio::test]
    async fn polls_reports_changes_and_runs_queued_commands_in_order() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Pause),
            volume: 20,
            title: "Song".into(),
            ..Default::default()
        });
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "ls60")]);
        assert!(manager.is_bound(3));

        assert_eq!(next_status(&mut rx).await.title, "Song");
        assert_eq!(manager.last_status(3).unwrap().volume, 20);

        // Queuing returns at once; the zone task runs the commands in order.
        manager.command(3, SpeakerCommand::Play).unwrap();
        manager.command(3, SpeakerCommand::SetVolume(35)).unwrap();
        let latest = status_matching(&mut rx, |s| s.volume == 35).await;
        assert_eq!(latest.mode, Some(Mode::Play));
        assert_eq!(
            fake.commands(),
            vec![SpeakerCommand::Play, SpeakerCommand::SetVolume(35)]
        );
        assert!(manager.command(9, SpeakerCommand::Pause).is_err());
    }

    #[tokio::test]
    async fn a_queued_volume_counts_until_the_speaker_reports_it() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            volume: 40,
            ..Default::default()
        });
        // A slow speaker: it takes the command but keeps reporting the old level.
        *fake.inert.lock().unwrap() = true;
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "m3")]);
        next_status(&mut rx).await;

        assert_eq!(manager.status_for_commands(3).unwrap().volume, 40);
        manager.command(3, SpeakerCommand::SetVolume(39)).unwrap();
        assert_eq!(manager.last_status(3).unwrap().volume, 40);
        assert_eq!(
            manager.status_for_commands(3).unwrap().volume,
            39,
            "the next step starts from the level just queued"
        );
        assert!(manager.status_for_commands(9).is_none());
    }

    #[tokio::test]
    async fn a_failed_volume_is_not_counted_as_applied() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Play),
            volume: 40,
            ..Default::default()
        });
        *fake.fail_commands.lock().unwrap() = true;
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(3, "m3")]);
        next_status(&mut rx).await;

        manager.command(3, SpeakerCommand::SetVolume(39)).unwrap();
        assert_eq!(manager.status_for_commands(3).unwrap().volume, 39);
        // Once the zone task has run (and failed) it, steps start from the speaker again.
        for _ in 0..50 {
            if manager.status_for_commands(3).unwrap().volume == 40 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("failed volume still counted");
    }

    #[tokio::test]
    async fn repeated_failures_report_unreachable_once() {
        let fake = FakeSpeaker::with_status(SpeakerStatus::default());
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(1, "lsx")]);
        assert_eq!(next_status(&mut rx).await.power, SpeakerPower::On);

        fake.set_failing(true);
        assert_eq!(next_status(&mut rx).await.power, SpeakerPower::Unreachable);
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "unreachable must not be re-sent every poll"
        );

        fake.set_failing(false);
        assert_eq!(next_status(&mut rx).await.power, SpeakerPower::On);
    }

    #[tokio::test]
    async fn refresh_republishes_an_unchanged_status() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            power: SpeakerPower::Standby,
            ..Default::default()
        });
        let timing = PollTiming {
            idle: Duration::from_secs(60),
            ..fast()
        };
        let (mut manager, mut rx) = manager_with(&fake, timing);
        manager.sync(&[target(4, "ls60")]);
        assert_eq!(next_status(&mut rx).await.power, SpeakerPower::Standby);

        manager.refresh(4);
        assert_eq!(
            next_status(&mut rx).await.power,
            SpeakerPower::Standby,
            "same status sent again after refresh"
        );
    }

    #[tokio::test]
    async fn sync_rebinds_changed_targets_and_drops_removed() {
        let fake = FakeSpeaker::with_status(SpeakerStatus::default());
        let (mut manager, _rx) = manager_with(&fake, fast());
        manager.sync(&[target(1, "a"), target(2, "b")]);
        assert!(manager.is_bound(1) && manager.is_bound(2));

        let mut moved = target(1, "a");
        moved.host = "10.0.0.99".into();
        manager.sync(&[moved.clone()]);
        assert!(manager.is_bound(1));
        assert!(!manager.is_bound(2));
        assert_eq!(manager.zones[&1].target, moved);

        manager.sync(&[]);
        assert!(!manager.is_bound(1));
    }

    /// A speaker that reports the new state a moment after the command (like the Mu-so going
    /// paused → playing) still reaches Loxone quickly: polling speeds up after a command even
    /// though the idle interval is long.
    #[tokio::test]
    async fn commands_trigger_fast_polling_while_the_speaker_settles() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            mode: Some(Mode::Pause),
            ..Default::default()
        });
        *fake.inert.lock().unwrap() = true;
        let timing = PollTiming {
            playing: Duration::from_secs(60),
            idle: Duration::from_secs(60),
            after_command: Duration::from_millis(30),
            after_command_window: Duration::from_secs(2),
            ..fast()
        };
        let (mut manager, mut rx) = manager_with(&fake, timing);
        manager.sync(&[target(3, "muso")]);
        assert_eq!(next_status(&mut rx).await.mode, Some(Mode::Pause));

        manager.command(3, SpeakerCommand::Play).unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(fake.commands(), vec![SpeakerCommand::Play]);
        // The speaker only now reports playing.
        fake.status.lock().unwrap().mode = Some(Mode::Play);

        let started = Instant::now();
        status_matching(&mut rx, |s| s.mode == Some(Mode::Play)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "playing state must arrive within the fast-poll window, not the 60 s idle interval"
        );
    }

    #[tokio::test]
    async fn play_after_power_on_waits_until_the_speaker_is_on() {
        let fake = FakeSpeaker::with_status(SpeakerStatus {
            power: SpeakerPower::Standby,
            ..Default::default()
        });
        *fake.wake_polls.lock().unwrap() = 3;
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(4, "ls60")]);
        assert_eq!(next_status(&mut rx).await.power, SpeakerPower::Standby);

        manager.command(4, SpeakerCommand::Power(true)).unwrap();
        manager.command(4, SpeakerCommand::Play).unwrap();
        status_matching(&mut rx, |s| s.mode == Some(Mode::Play)).await;
        assert_eq!(
            fake.commands(),
            vec![SpeakerCommand::Power(true), SpeakerCommand::Play]
        );
        assert!(
            !*fake.played_while_off.lock().unwrap(),
            "Play must wait until the speaker reports on"
        );
    }

    #[tokio::test]
    async fn a_failing_command_does_not_stop_the_zone() {
        let fake = FakeSpeaker::with_status(SpeakerStatus::default());
        let (mut manager, mut rx) = manager_with(&fake, fast());
        manager.sync(&[target(1, "a")]);
        next_status(&mut rx).await;

        fake.set_failing(true);
        manager.command(1, SpeakerCommand::Pause).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        fake.set_failing(false);
        manager.command(1, SpeakerCommand::SetVolume(9)).unwrap();
        status_matching(&mut rx, |s| s.volume == 9).await;
    }

    #[test]
    fn default_command_budget_exceeds_one_request() {
        // Stream800 requests time out after 1.5 s each; a poll or toggle is 2–3 of them.
        assert!(PollTiming::default().request_timeout >= Duration::from_secs(3));
    }

    #[tokio::test]
    async fn only_play_pause_power_open_the_fast_poll_window() {
        let fake = FakeSpeaker::with_status(SpeakerStatus::default());
        let timing = PollTiming {
            playing: Duration::from_secs(60),
            idle: Duration::from_secs(60),
            after_command: Duration::from_millis(20),
            after_command_window: Duration::from_secs(5),
            ..fast()
        };
        let (mut manager, mut rx) = manager_with(&fake, timing);
        manager.sync(&[target(1, "ls60")]);
        next_status(&mut rx).await;

        // A volume step re-polls once, then waits the (long) idle interval again.
        manager.command(1, SpeakerCommand::SetVolume(12)).unwrap();
        assert_eq!(next_status(&mut rx).await.volume, 12);
        fake.status.lock().unwrap().title = "changed later".into();
        assert!(
            tokio::time::timeout(Duration::from_millis(300), rx.recv())
                .await
                .is_err(),
            "no fast polling after a volume change"
        );

        // A pause does open the window: the later change shows up quickly.
        manager.command(1, SpeakerCommand::Pause).unwrap();
        status_matching(&mut rx, |s| s.title == "changed later").await;
    }

    #[tokio::test]
    async fn kinds_without_backend_are_not_bound() {
        let (tx, _rx) = mpsc::channel(4);
        let mut manager = SpeakerManager::with_connector(tx, Arc::new(|_, _| None), fast());
        manager.sync(&[target(1, "a")]);
        assert!(!manager.is_bound(1));
        assert!(manager.last_status(1).is_none());
    }
}
