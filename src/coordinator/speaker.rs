//! Speaker backends in the coordinator: discovery-driven binding, status → registry, transport.

use std::sync::Arc;

use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::{
    cast::CastPlaybackManager,
    config::{LastPlayed, ZoneConfig},
    loxone_config::ZoneDescriptor,
    player_state::{Mode, PlayerState, Playerid},
    remote::{IoCommand, IoEvent, Repeat},
    speaker::{
        airable_radio_id,
        binding::{auto_bind_by_name, is_bound, resolve_targets, ZoneSpeakerTarget},
        discovery::remember,
        map::status_to_player_state,
        plays_airable_radio, DiscoveredSpeaker, PlayMode, RepeatMode, SpeakerCommand, SpeakerEvent,
        SpeakerKind, SpeakerManager, SpeakerPower, SpeakerStation, SpeakerStatus, AIRABLE_KIND,
    },
    zone_enrich::{enrich_zone_state, proxied_cover_url},
    zone_registry::{ZoneRegistry, ZoneUpdate},
    zone_transport::VolumeStep,
    zone_volume,
};

use super::{
    apply_zone_update,
    cast::{release_cast_zone, zone_name_for},
    preprocess_zone_update,
};

/// Persist name-based bindings for unbound zones, then (re)bind the manager to the config.
/// Returns the zones' speaker targets.
pub(crate) fn sync_speakers(
    manager: &mut SpeakerManager,
    discovered: &[DiscoveredSpeaker],
) -> Vec<ZoneSpeakerTarget> {
    let mut config = ZoneConfig::get();
    let new_bindings = auto_bind_by_name(&config, discovered);
    if !new_bindings.is_empty() {
        let result = ZoneConfig::update(|cfg| {
            for (player_id, speaker_id) in &new_bindings {
                if let Some(player) = cfg.players.iter_mut().find(|p| p.player_id == *player_id) {
                    player.speaker_id = Some(speaker_id.clone());
                }
            }
            Ok(cfg.clone())
        });
        match result {
            Ok(updated) => {
                for (player_id, speaker_id) in &new_bindings {
                    info!(
                        player_id,
                        speaker_id = %speaker_id,
                        "zone bound to speaker by name"
                    );
                }
                config = updated;
            }
            Err(e) => warn!(error = %e, "failed to persist speaker bindings"),
        }
    }
    let (targets, problems) = resolve_targets(&config, discovered);
    for problem in problems {
        warn!(
            player_id = problem.player_id,
            problem = %problem.message,
            "speaker binding misconfigured"
        );
    }
    manager.sync(&targets);
    targets
}

/// The station the zone's speaker plays from its own app, with the speaker's API, when the
/// speaker can play it again.
pub(crate) fn current_speaker_station(
    manager: &SpeakerManager,
    playerid: Playerid,
) -> Option<(String, SpeakerStation)> {
    let kind = manager.kind(playerid.0)?;
    let station = manager.status_for_commands(playerid.0)?.station?;
    Some((kind.as_str().to_string(), (*station).clone()))
}

/// Commands that play a station favorite on the zone's speaker, or why it cannot (pure; see
/// [`play_speaker_station`]). A favorite only plays on the kind of speaker it was saved from,
/// as another vendor's API does not know the station; except an airable radio station, which
/// a KEF and a B&O speaker both play by its id ([`airable_radio_id`]).
pub(crate) fn plan_speaker_station(
    bound_kind: Option<&str>,
    favorite_kind: &str,
    media: serde_json::Value,
) -> Result<Vec<SpeakerCommand>, &'static str> {
    let Some(bound_kind) = bound_kind else {
        return Err("no speaker bound to zone");
    };
    let shared_station = plays_airable_radio(bound_kind)
        && (plays_airable_radio(favorite_kind) || favorite_kind == AIRABLE_KIND)
        && airable_radio_id(&media).is_some();
    if !bound_kind.eq_ignore_ascii_case(favorite_kind) && !shared_station {
        return Err("saved from another kind of speaker");
    }
    // No separate power-on: the speaker wakes itself into network playback for a station (a
    // KEF woken with its last input would start that input, e.g. TV).
    Ok(vec![SpeakerCommand::PlayStation(Arc::new(media))])
}

/// Play a room favorite saved from the zone's speaker on that speaker. Cast radio playing on
/// the zone is stopped first, so the speaker's own playback shows again.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn play_speaker_station(
    playerid: Playerid,
    kind: &str,
    media: serde_json::Value,
    manager: &SpeakerManager,
    cast_manager: &mut CastPlaybackManager,
    registry: &mut ZoneRegistry,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    cover_proxy_base: &str,
    events: &broadcast::Sender<IoEvent>,
) {
    let bound = manager.kind(playerid.0).map(|k| k.as_str());
    let commands = match plan_speaker_station(bound, kind, media) {
        Ok(commands) => commands,
        Err(reason) => {
            warn!(player_id = playerid.0, favorite_kind = %kind, reason, "room favorite not played");
            return;
        }
    };
    let cast_stopped = cast_manager.stop_zone(playerid);
    if cast_stopped.is_some() {
        release_cast_zone(
            playerid,
            registry,
            zones,
            audioserver_serial,
            cover_proxy_base,
            events,
        );
    }
    // The speaker starts only once our Cast session has let go of it, or the late stop
    // interrupts what it plays.
    let queued = match cast_stopped {
        Some(stopped) => manager.command_after(playerid.0, commands, stopped.wait()),
        None => commands
            .into_iter()
            .try_for_each(|command| manager.command(playerid.0, command)),
    };
    if let Err(e) = queued {
        warn!(player_id = playerid.0, error = %e, "room favorite not queued");
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn handle_speaker_event(
    event: SpeakerEvent,
    manager: &mut SpeakerManager,
    discovered: &mut Vec<DiscoveredSpeaker>,
    registry: &mut ZoneRegistry,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    cover_proxy_base: &str,
    events: &broadcast::Sender<IoEvent>,
) {
    match event {
        SpeakerEvent::Discovered(found) => {
            // Speakers missing from one browse stay known; the zone's poll loop reports a
            // speaker that is really gone as unreachable.
            let new_ids: Vec<String> = found
                .iter()
                .filter(|f| !discovered.iter().any(|k| k.id == f.id))
                .map(|f| f.id.clone())
                .collect();
            if remember(discovered, found) {
                let targets = sync_speakers(manager, discovered);
                // Once per speaker: a zone without a `speaker_id` shows nothing played from
                // the speaker's own app, which is easy to miss from the logs alone.
                for speaker in discovered
                    .iter()
                    .filter(|s| new_ids.contains(&s.id) && !is_bound(s, &targets))
                {
                    warn!(
                        speaker_id = %speaker.id,
                        name = %speaker.name,
                        host = %speaker.host,
                        "speaker not bound to any zone; pick it for its zone on the admin page"
                    );
                }
            }
        }
        SpeakerEvent::Status { player_id, status } => publish_speaker_status(
            Playerid(player_id),
            &status,
            manager.kind(player_id),
            registry,
            zones,
            audioserver_serial,
            cover_proxy_base,
            events,
        ),
        SpeakerEvent::Queue {
            player_id,
            list_path,
            rows,
        } => set_zone_queue(
            Playerid(player_id),
            &list_path,
            &rows,
            manager,
            cover_proxy_base,
            events,
        ),
        // Handled by the coordinator loop, which has the Cast manager.
        SpeakerEvent::RadioFailed { .. } => {}
    }
}

/// Make the rows of the list the zone's speaker plays from its queue, tell the App the queue
/// changed (`audio_queue_event`), and poll again so `audio_event` marks the playing row. Rows of
/// a list the speaker no longer plays (it moved on while they were read) are dropped.
fn set_zone_queue(
    playerid: Playerid,
    list_path: &str,
    rows: &[serde_json::Value],
    manager: &SpeakerManager,
    cover_proxy_base: &str,
    events: &broadcast::Sender<IoEvent>,
) {
    if !manager.is_listed(playerid.0, list_path) {
        debug!(
            player_id = playerid.0,
            "speaker list dropped: it plays another"
        );
        return;
    }
    let cover = |url: &str| proxied_cover_url(cover_proxy_base, url, "x");
    let size = crate::zone_queue::set_list(playerid.0, list_path, rows, &cover);
    info!(player_id = playerid.0, size, "zone queue changed");
    let _ = events.send(IoEvent::QueueChanged {
        playerid: playerid.0,
        size,
    });
    manager.refresh(playerid.0);
}

/// Mirror a speaker poll into the zone registry. Skipped entirely while a Cast radio session
/// owns the zone, so the speaker's own volume does not overwrite the level set during radio;
/// the manager is refreshed when the session ends (see the coordinator loop).
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_speaker_status(
    playerid: Playerid,
    status: &SpeakerStatus,
    kind: Option<SpeakerKind>,
    registry: &mut ZoneRegistry,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    cover_proxy_base: &str,
    events: &broadcast::Sender<IoEvent>,
) {
    if registry.is_cast_owned(playerid) {
        return;
    }
    // A Qobuz track that plays: remember what it shows, so replaying it from recents or a
    // favorite shows its title.
    crate::qobuz::remember_playing(
        &status.track_path,
        &status.title,
        &status.artist,
        &status.album,
        &status.cover_url,
    );
    if status.power == SpeakerPower::On {
        let stored = zone_volume::get(playerid);
        if stored.is_none_or(|v| v.level != status.volume || v.muted != status.muted) {
            if let Err(e) = zone_volume::set(playerid, status.volume, status.muted) {
                warn!(player_id = playerid.0, error = %e, "failed to persist speaker volume");
            }
        }
    }
    let mut state =
        status_to_player_state(playerid, status, kind.is_some_and(SpeakerKind::can_skip));
    let shuffle = status.play_mode.is_some_and(|m| m.shuffle);
    if let Some((qindex, qid)) =
        crate::zone_queue::observe(playerid.0, &status.list_path, &status.track_path, shuffle)
    {
        state.qindex = qindex;
        state.qid = Some(qid);
    }
    if let Some(kind) = kind {
        remember_last_played(playerid, status, kind);
        if status.power == SpeakerPower::Standby {
            if let Some(last) = stored_last_played(playerid, kind) {
                show_last_played(&mut state, &last);
            }
        }
    }
    let state = enrich_zone_state(
        state,
        playerid,
        zone_name_for(zones, playerid.0),
        None,
        audioserver_serial,
        cover_proxy_base,
    );
    let mut update = ZoneUpdate::SetPlayerState {
        player_id: playerid,
        state,
        source: None,
    };
    preprocess_zone_update(registry, &mut update);
    apply_zone_update(registry, update, events);
}

/// What a speaker poll plays that the speaker can play again later: a station from its own
/// app, or a Qobuz item (pure).
pub(crate) fn last_played_from(status: &SpeakerStatus, kind: SpeakerKind) -> Option<LastPlayed> {
    if status.power != SpeakerPower::On || status.mode != Some(Mode::Play) {
        return None;
    }
    let speaker_kind = kind.as_str().to_string();
    if let Some(station) = &status.station {
        let name = if status.station_name.is_empty() {
            &status.title
        } else {
            &status.station_name
        };
        if name.is_empty() {
            return None;
        }
        return Some(LastPlayed {
            speaker_kind,
            audiopath: station.audiopath.clone(),
            station: name.clone(),
            cover_url: status.cover_url.clone(),
            media: station.media.clone(),
            ..Default::default()
        });
    }
    let audiopath = crate::qobuz::track_audiopath(&status.track_path)?;
    if !kind.plays_qobuz() || status.title.is_empty() {
        return None;
    }
    let info = crate::qobuz::ItemInfo {
        title: status.title.clone(),
        artist: status.artist.clone(),
        album: status.album.clone(),
        cover_url: status.cover_url.clone(),
    };
    let media = crate::qobuz::media_for(&audiopath, Some(&info))?;
    Some(LastPlayed {
        speaker_kind,
        audiopath,
        title: info.title,
        artist: info.artist,
        album: info.album,
        cover_url: info.cover_url,
        media,
        ..Default::default()
    })
}

/// Keep what the speaker plays as the zone's last played item (written only when it changes).
fn remember_last_played(playerid: Playerid, status: &SpeakerStatus, kind: SpeakerKind) {
    let Some(item) = last_played_from(status, kind) else {
        return;
    };
    let unchanged = ZoneConfig::with_player(playerid.0, |p| p.last_played.as_ref() == Some(&item))
        .unwrap_or(false);
    if unchanged {
        return;
    }
    let result = ZoneConfig::update_deferred(|cfg| {
        cfg.ensure_player_stub(playerid.0).last_played = Some(item);
        Ok(())
    });
    if let Err(e) = result {
        warn!(player_id = playerid.0, error = %e, "failed to persist last played item");
    }
}

/// The zone's last played item, if its speaker (of this kind) can play it again.
fn stored_last_played(playerid: Playerid, kind: SpeakerKind) -> Option<LastPlayed> {
    ZoneConfig::with_player(playerid.0, |p| p.last_played.clone())?
        .filter(|last| last.speaker_kind == kind.as_str())
}

/// A sleeping speaker reports an empty player, which the Loxone App shows as "No Music
/// Selected": show what the zone played last instead. It stays stopped; Play plays it again
/// (see [`plan_speaker_commands`]).
pub(crate) fn show_last_played(state: &mut PlayerState, last: &LastPlayed) {
    state.title = last.title.clone();
    state.artist = last.artist.clone();
    state.album = last.album.clone();
    state.station = last.station.clone();
    state.cover_url = last.cover_url.clone();
    state.audiopath = last.audiopath.clone();
}

/// Speaker commands for one Loxone transport command (pure; see [`run_speaker_transport`]).
///
/// An absolute level goes through `clamp_absolute` (Loxone presets: step grid and max
/// volume). A relative step is only capped at `max_volume`: rounding it to the step grid would
/// pull small steps back to the current level, so the button would do nothing.
pub(crate) fn plan_speaker_commands(
    cmd: &IoCommand,
    kind: Option<SpeakerKind>,
    last: Option<&SpeakerStatus>,
    last_played: Option<&LastPlayed>,
    fallback_volume: u8,
    max_volume: u8,
    clamp_absolute: impl Fn(u8) -> u8,
) -> Vec<SpeakerCommand> {
    match cmd {
        IoCommand::Pause(_) => vec![SpeakerCommand::Pause],
        IoCommand::Play(_, None) => {
            // A sleeping speaker wakes with an empty player that `play` cannot start: play the
            // zone's last item again instead (the speaker wakes itself for it).
            let asleep = last.is_some_and(|s| s.power == SpeakerPower::Standby);
            let replay = last_played
                .filter(|item| asleep && kind.is_some_and(|k| k.as_str() == item.speaker_kind));
            match replay {
                Some(item) if item.is_station() => {
                    vec![SpeakerCommand::PlayStation(Arc::new(item.media.clone()))]
                }
                Some(item) => vec![SpeakerCommand::PlayItem(Arc::new(item.media.clone()))],
                None if last.is_some_and(|s| s.power != SpeakerPower::On) => {
                    vec![SpeakerCommand::Power(true), SpeakerCommand::Play]
                }
                None => vec![SpeakerCommand::Play],
            }
        }
        IoCommand::Volume(_, step) => {
            let current = last
                .filter(|s| s.power == SpeakerPower::On)
                .map(|s| s.volume)
                .unwrap_or(fallback_volume);
            let level = match step {
                VolumeStep::Absolute(level) => clamp_absolute((*level).clamp(0, 100) as u8),
                VolumeStep::Delta(delta) => {
                    (i32::from(current) + delta).clamp(0, i32::from(max_volume)) as u8
                }
            };
            vec![SpeakerCommand::SetVolume(level)]
        }
        // Only within a track that is playing or paused; live radio has no position.
        IoCommand::Position(_, seconds) => match last {
            Some(s)
                if s.power == SpeakerPower::On
                    && s.mode.is_some()
                    && !s.live
                    && s.duration_s > 0 =>
            {
                vec![SpeakerCommand::Seek(
                    (*seconds).clamp(0, s.duration_s as i32) as u32,
                )]
            }
            _ => Vec::new(),
        },
        // Repeat and shuffle: one speaker setting, so the other half is kept from the last poll.
        IoCommand::Repeat(_, _) | IoCommand::Shuffle(_, _) => match last {
            Some(s)
                if kind.is_some_and(SpeakerKind::sets_play_mode) && s.power == SpeakerPower::On =>
            {
                let current = s.play_mode.unwrap_or_default();
                let mode = match cmd {
                    IoCommand::Repeat(_, repeat) => PlayMode {
                        repeat: match repeat {
                            Repeat::Off => RepeatMode::Off,
                            Repeat::All => RepeatMode::All,
                            Repeat::One => RepeatMode::One,
                        },
                        ..current
                    },
                    IoCommand::Shuffle(_, on) => PlayMode {
                        shuffle: on.unwrap_or(!current.shuffle),
                        ..current
                    },
                    _ => current,
                };
                vec![SpeakerCommand::SetPlayMode(mode)]
            }
            _ => Vec::new(),
        },
        // Next / previous track of what plays (an album, a playlist); live radio has none.
        IoCommand::QueuePlus(_) | IoCommand::QueueMinus(_) => match last {
            Some(s)
                if kind.is_some_and(SpeakerKind::can_skip)
                    && s.power == SpeakerPower::On
                    && s.mode.is_some()
                    && !s.live =>
            {
                vec![SpeakerCommand::Skip(matches!(cmd, IoCommand::QueuePlus(_)))]
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Queue a Loxone transport command on the zone's speaker (non-blocking; the zone's own task
/// runs the commands in order and logs failures).
pub(crate) fn run_speaker_transport(cmd: &IoCommand, playerid: Playerid, manager: &SpeakerManager) {
    // Includes a volume queued a moment ago, so quick volume steps add up.
    let last = manager.status_for_commands(playerid.0);
    let fallback = zone_volume::get(playerid)
        .map(|v| v.level)
        .unwrap_or(zone_volume::DEFAULT_FALLBACK_LEVEL);
    let (max_volume, last_played) =
        ZoneConfig::with_player(playerid.0, |m| (m.loxone_max_volume, m.last_played.clone()))
            .unwrap_or_default();
    let max_volume = max_volume.unwrap_or(100).clamp(1, 100);
    let kind = manager.kind(playerid.0);
    let last_played = last_played.as_ref();
    let commands = plan_speaker_commands(
        cmd,
        kind,
        last.as_ref(),
        last_played,
        fallback,
        max_volume,
        |level| {
            ZoneConfig::with_player(playerid.0, |m| {
                zone_volume::clamp_volume_to_preset(level, m)
            })
            .unwrap_or(level)
        },
    );
    if commands.is_empty() {
        debug!(
            player_id = playerid.0,
            "transport command not supported by speaker backend"
        );
        return;
    }
    for command in commands {
        if let Err(e) = manager.command(playerid.0, command.clone()) {
            warn!(player_id = playerid.0, ?command, error = %e, "speaker command not queued");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AudioserverConfigFile, PlayerMapping};
    use crate::player_state::Mode;
    use crate::speaker::{binding::ZoneSpeakerTarget, fake, fake::FakeSpeaker, SpeakerKind};
    use crate::zone_registry::PlaybackSource;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn playing_status() -> SpeakerStatus {
        SpeakerStatus {
            mode: Some(Mode::Play),
            volume: 40,
            source: "wifi".into(),
            title: "Hey Jude".into(),
            artist: "The Beatles".into(),
            cover_url: "http://192.168.50.209/art.jpg".into(),
            duration_s: 431,
            position_s: 5,
            ..Default::default()
        }
    }

    fn with_zone_config(f: impl FnOnce()) {
        AudioserverConfigFile::with_test_cache(
            AudioserverConfigFile {
                audioserver: ZoneConfig {
                    players: vec![PlayerMapping {
                        player_id: 2,
                        name: "Mu-so Qb".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
            f,
        );
    }

    #[test]
    fn speaker_status_publishes_audio_event_with_metadata() {
        with_zone_config(|| {
            let (events, mut rx) = broadcast::channel(8);
            let mut registry = ZoneRegistry::new();
            publish_speaker_status(
                Playerid(2),
                &playing_status(),
                None,
                &mut registry,
                &[],
                "504F94FF1BB3",
                "http://10.0.0.2:7091",
                &events,
            );
            let IoEvent::State(state) = rx.try_recv().expect("audio_event") else {
                panic!("expected state event");
            };
            assert_eq!(state.title, "Hey Jude");
            assert_eq!(state.mode, Mode::Play);
            assert_eq!(state.volume, 40.0);
            assert!(state.cover_url.contains("/cors-proxy?url="));
            assert_eq!(registry.source(Playerid(2)), PlaybackSource::External);
            assert_eq!(zone_volume::get(Playerid(2)).unwrap().level, 40);

            // Same status again: deduplicated, no second event.
            publish_speaker_status(
                Playerid(2),
                &playing_status(),
                None,
                &mut registry,
                &[],
                "504F94FF1BB3",
                "http://10.0.0.2:7091",
                &events,
            );
            assert!(rx.try_recv().is_err());
        });
    }

    #[test]
    fn cast_radio_session_wins_over_speaker_polls() {
        with_zone_config(|| {
            let (events, mut rx) = broadcast::channel(8);
            let mut registry = ZoneRegistry::new();
            registry.apply(ZoneUpdate::SetSource {
                player_id: Playerid(2),
                source: PlaybackSource::CastRadio {
                    station_id: "tunein:station:s1".into(),
                },
            });
            publish_speaker_status(
                Playerid(2),
                &playing_status(),
                None,
                &mut registry,
                &[],
                "504F94FF1BB3",
                "http://10.0.0.2:7091",
                &events,
            );
            assert!(rx.try_recv().is_err());
            assert!(registry.is_cast_owned(Playerid(2)));
            assert!(
                zone_volume::get(Playerid(2)).is_none(),
                "speaker volume must not overwrite the level set during radio"
            );
        });
    }

    #[tokio::test]
    async fn the_list_a_speaker_plays_from_becomes_the_zone_queue() {
        let _config = AudioserverConfigFile::lock_for_test();
        let list = "qobuz:/playlist?id=7";
        let playing = SpeakerStatus {
            list_path: list.into(),
            track_path: "qobuz:/track?id=2".into(),
            ..playing_status()
        };
        let fake_speaker = FakeSpeaker::with_status(playing.clone());
        let (tx, mut rx) = mpsc::channel(16);
        let mut manager = SpeakerManager::with_connector(
            tx,
            fake::connector(&fake_speaker),
            crate::speaker::manager::PollTiming {
                playing: Duration::from_secs(60),
                idle: Duration::from_secs(60),
                after_command: Duration::from_millis(20),
                after_command_window: Duration::from_millis(100),
                request_timeout: Duration::from_millis(200),
                failures_until_unreachable: 3,
                wake_timeout: Duration::from_secs(2),
            },
        );
        manager.sync(&[ZoneSpeakerTarget {
            player_id: 2,
            speaker_id: "naim".into(),
            kind: SpeakerKind::NaimStream800,
            host: "10.0.0.7".into(),
        }]);
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();

        let (events, mut event_rx) = broadcast::channel(8);
        let mut registry = ZoneRegistry::new();
        let row = |id: &str| serde_json::json!({"type": "audio", "title": id, "path": format!("qobuz:/track?id={id}")});
        let mut queue_event = |list_path: &str, registry: &mut ZoneRegistry| {
            handle_speaker_event(
                SpeakerEvent::Queue {
                    player_id: 2,
                    list_path: list_path.into(),
                    rows: vec![row("1"), row("2")],
                },
                &mut manager,
                &mut Vec::new(),
                registry,
                &[],
                "504F94FF1BB3",
                "http://10.0.0.2:7091",
                &events,
            )
        };
        // Rows of a list the speaker no longer plays are dropped.
        queue_event("qobuz:/album?id=old", &mut registry);
        assert!(event_rx.try_recv().is_err());
        assert_eq!(crate::zone_queue::page(2, 0, 50).1, 0);

        queue_event(list, &mut registry);
        match event_rx.try_recv() {
            Ok(IoEvent::QueueChanged {
                playerid: 2,
                size: 2,
            }) => {}
            other => panic!("expected a queue change, got {other:?}"),
        }
        let (items, ..) = crate::zone_queue::page(2, 0, 50);

        // The next poll marks the playing row in audio_event.
        publish_speaker_status(
            Playerid(2),
            &playing,
            None,
            &mut registry,
            &[],
            "504F94FF1BB3",
            "http://10.0.0.2:7091",
            &events,
        );
        let IoEvent::State(state) = event_rx.try_recv().expect("audio_event") else {
            panic!("expected state event");
        };
        assert_eq!(state.qindex, 1);
        assert_eq!(state.qid.as_deref(), items[1]["unique_id"].as_str());
        crate::zone_queue::set_list(2, "", &[], &|u| u.to_string());
    }

    #[tokio::test]
    async fn transport_reaches_bound_speaker_in_order() {
        // run_speaker_transport reads the process-wide config (presets, stored volume).
        let _config = AudioserverConfigFile::lock_for_test();
        let fake_speaker = FakeSpeaker::with_status(SpeakerStatus {
            power: SpeakerPower::Standby,
            volume: 20,
            ..Default::default()
        });
        let (tx, mut rx) = mpsc::channel(16);
        let mut manager = SpeakerManager::with_connector(
            tx,
            fake::connector(&fake_speaker),
            crate::speaker::manager::PollTiming {
                playing: Duration::from_millis(20),
                idle: Duration::from_millis(20),
                after_command: Duration::from_millis(20),
                after_command_window: Duration::from_millis(100),
                request_timeout: Duration::from_millis(200),
                failures_until_unreachable: 3,
                wake_timeout: Duration::from_secs(2),
            },
        );
        manager.sync(&[ZoneSpeakerTarget {
            player_id: 2,
            speaker_id: "naim".into(),
            kind: SpeakerKind::NaimStream800,
            host: "10.0.0.7".into(),
        }]);
        // Wait for the first poll so the manager knows the speaker is in standby.
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();

        // Queued, not awaited: the zone task runs power-on, waits for "on", then plays.
        run_speaker_transport(&IoCommand::Play(Playerid(2), None), Playerid(2), &manager);
        loop {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                SpeakerEvent::Status { status, .. } if status.mode == Some(Mode::Play) => break,
                _ => {}
            }
        }
        run_speaker_transport(
            &IoCommand::Volume(Playerid(2), VolumeStep::Delta(5)),
            Playerid(2),
            &manager,
        );
        run_speaker_transport(
            &IoCommand::Shuffle(Playerid(2), None),
            Playerid(2),
            &manager,
        );
        loop {
            match tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap()
            {
                SpeakerEvent::Status { status, .. }
                    if status.volume == 25 && status.play_mode.is_some() =>
                {
                    break
                }
                _ => {}
            }
        }
        assert_eq!(
            fake_speaker.commands(),
            vec![
                SpeakerCommand::Power(true),
                SpeakerCommand::Play,
                SpeakerCommand::SetVolume(25),
                SpeakerCommand::SetPlayMode(PlayMode {
                    repeat: RepeatMode::Off,
                    shuffle: true
                }),
            ]
        );
    }

    fn on(volume: u8) -> SpeakerStatus {
        SpeakerStatus {
            volume,
            mode: Some(Mode::Pause),
            ..Default::default()
        }
    }

    /// Presets used by most tests: max volume 80, no step grid.
    fn plan(cmd: IoCommand, last: Option<SpeakerStatus>) -> Vec<SpeakerCommand> {
        plan_speaker_commands(
            &cmd,
            Some(SpeakerKind::NaimStream800),
            last.as_ref(),
            None,
            50,
            80,
            |v| v.min(80),
        )
    }

    #[test]
    fn pause_and_play_map_directly() {
        assert_eq!(
            plan(IoCommand::Pause(Playerid(1)), Some(on(10))),
            vec![SpeakerCommand::Pause]
        );
        assert_eq!(
            plan(IoCommand::Play(Playerid(1), None), Some(on(10))),
            vec![SpeakerCommand::Play]
        );
        assert_eq!(
            plan(IoCommand::Play(Playerid(1), None), None),
            vec![SpeakerCommand::Play]
        );
    }

    #[test]
    fn play_from_standby_powers_on_first() {
        let standby = SpeakerStatus {
            power: SpeakerPower::Standby,
            ..Default::default()
        };
        assert_eq!(
            plan(IoCommand::Play(Playerid(1), None), Some(standby)),
            vec![SpeakerCommand::Power(true), SpeakerCommand::Play]
        );
    }

    #[test]
    fn volume_delta_uses_speaker_level_then_clamps() {
        assert_eq!(
            plan(
                IoCommand::Volume(Playerid(1), VolumeStep::Delta(3)),
                Some(on(30))
            ),
            vec![SpeakerCommand::SetVolume(33)]
        );
        assert_eq!(
            plan(
                IoCommand::Volume(Playerid(1), VolumeStep::Delta(-40)),
                Some(on(30))
            ),
            vec![SpeakerCommand::SetVolume(0)]
        );
        // Preset max volume (80 here) caps the result.
        assert_eq!(
            plan(
                IoCommand::Volume(Playerid(1), VolumeStep::Absolute(95)),
                Some(on(30))
            ),
            vec![SpeakerCommand::SetVolume(80)]
        );
    }

    #[test]
    fn relative_steps_are_not_pulled_back_by_the_step_grid() {
        // Volume step preset 5: absolute levels snap to the grid, small relative steps still
        // move the volume instead of rounding back to the current level.
        let grid5 = |v: u8| ((f32::from(v) / 5.0).round() * 5.0) as u8;
        let plan5 =
            |cmd: IoCommand| plan_speaker_commands(&cmd, None, Some(&on(40)), None, 50, 100, grid5);
        assert_eq!(
            plan5(IoCommand::Volume(Playerid(1), VolumeStep::Delta(1))),
            vec![SpeakerCommand::SetVolume(41)]
        );
        assert_eq!(
            plan5(IoCommand::Volume(Playerid(1), VolumeStep::Delta(-2))),
            vec![SpeakerCommand::SetVolume(38)]
        );
        assert_eq!(
            plan5(IoCommand::Volume(Playerid(1), VolumeStep::Absolute(43))),
            vec![SpeakerCommand::SetVolume(45)]
        );
        // Relative steps still respect the max volume.
        assert_eq!(
            plan(
                IoCommand::Volume(Playerid(1), VolumeStep::Delta(60)),
                Some(on(30))
            ),
            vec![SpeakerCommand::SetVolume(80)]
        );
    }

    #[test]
    fn volume_delta_falls_back_when_speaker_unknown_or_off() {
        assert_eq!(
            plan(IoCommand::Volume(Playerid(1), VolumeStep::Delta(1)), None),
            vec![SpeakerCommand::SetVolume(51)]
        );
        let standby = SpeakerStatus {
            power: SpeakerPower::Standby,
            volume: 5,
            ..Default::default()
        };
        assert_eq!(
            plan(
                IoCommand::Volume(Playerid(1), VolumeStep::Delta(1)),
                Some(standby)
            ),
            vec![SpeakerCommand::SetVolume(51)]
        );
    }

    #[test]
    fn station_favorite_plays_only_on_its_kind_of_speaker() {
        let media = serde_json::json!({"path": "vtuner:x"});
        let play = SpeakerCommand::PlayStation(Arc::new(media.clone()));
        // Also from standby: the speaker wakes itself for the station.
        assert_eq!(
            plan_speaker_station(Some("naim_stream800"), "naim_stream800", media.clone()),
            Ok(vec![play])
        );
        assert!(
            plan_speaker_station(Some("kef_stream800"), "naim_stream800", media.clone()).is_err()
        );
        assert!(plan_speaker_station(None, "naim_stream800", media).is_err());
    }

    #[test]
    fn an_airable_station_plays_on_a_kef_and_a_beo() {
        let kef = serde_json::json!({"path": "airable:https://1.airable.io/id/airable/radio/42"});
        let beo = serde_json::json!({"beoradio": {"stationId": "42"}});
        for (bound, saved, media) in [
            ("beo", "kef_stream800", &kef),
            ("kef_stream800", "beo", &beo),
        ] {
            assert_eq!(
                plan_speaker_station(Some(bound), saved, media.clone()),
                Ok(vec![SpeakerCommand::PlayStation(Arc::new(media.clone()))])
            );
            // Not on a Naim: its radio is another directory.
            assert!(plan_speaker_station(Some("naim_stream800"), saved, media.clone()).is_err());
        }
        // A station from the airable search plays on either, not on a Naim.
        let found = crate::speaker::airable_station_media("42");
        for bound in ["kef_stream800", "beo"] {
            assert!(plan_speaker_station(Some(bound), "airable", found.clone()).is_ok());
        }
        assert!(plan_speaker_station(Some("naim_stream800"), "airable", found).is_err());
        // A KEF station that is not airable radio (a podcast, …) stays on KEF.
        let podcast = serde_json::json!({"path": "airable:https://1.airable.io/id/airable/feed/7"});
        assert!(plan_speaker_station(Some("beo"), "kef_stream800", podcast).is_err());
    }

    #[test]
    fn repeat_and_shuffle_set_the_speakers_play_mode() {
        let repeating = SpeakerStatus {
            play_mode: Some(PlayMode {
                repeat: RepeatMode::All,
                shuffle: false,
            }),
            ..on(1)
        };
        // Each button keeps the other half of the setting.
        assert_eq!(
            plan(
                IoCommand::Shuffle(Playerid(1), Some(true)),
                Some(repeating.clone())
            ),
            vec![SpeakerCommand::SetPlayMode(PlayMode {
                repeat: RepeatMode::All,
                shuffle: true
            })]
        );
        assert_eq!(
            plan(
                IoCommand::Shuffle(Playerid(1), None),
                Some(repeating.clone())
            ),
            vec![SpeakerCommand::SetPlayMode(PlayMode {
                repeat: RepeatMode::All,
                shuffle: true
            })],
            "a bare shuffle toggles"
        );
        assert_eq!(
            plan(IoCommand::Repeat(Playerid(1), Repeat::One), Some(repeating)),
            vec![SpeakerCommand::SetPlayMode(PlayMode {
                repeat: RepeatMode::One,
                shuffle: false
            })]
        );
        // Unknown mode counts as normal; nothing without a speaker that is on.
        assert_eq!(
            plan(IoCommand::Repeat(Playerid(1), Repeat::All), Some(on(1))),
            vec![SpeakerCommand::SetPlayMode(PlayMode {
                repeat: RepeatMode::All,
                shuffle: false
            })]
        );
        let asleep = SpeakerStatus {
            power: SpeakerPower::Standby,
            ..on(1)
        };
        assert!(plan(IoCommand::Repeat(Playerid(1), Repeat::All), Some(asleep)).is_empty());
        assert!(plan(IoCommand::Repeat(Playerid(1), Repeat::All), None).is_empty());
        for kind in [SpeakerKind::Beo, SpeakerKind::KefLegacy] {
            let planned = plan_speaker_commands(
                &IoCommand::Shuffle(Playerid(1), Some(true)),
                Some(kind),
                Some(&on(1)),
                None,
                50,
                80,
                |v| v,
            );
            assert!(planned.is_empty(), "{kind:?} does not set its play mode");
        }
    }

    #[test]
    fn skip_buttons_move_through_a_track_list_only() {
        assert_eq!(
            plan(IoCommand::QueuePlus(Playerid(1)), Some(on(1))),
            vec![SpeakerCommand::Skip(true)]
        );
        assert_eq!(
            plan(IoCommand::QueueMinus(Playerid(1)), Some(on(1))),
            vec![SpeakerCommand::Skip(false)]
        );
        let radio = SpeakerStatus {
            live: true,
            ..on(1)
        };
        assert!(plan(IoCommand::QueuePlus(Playerid(1)), Some(radio)).is_empty());
        let idle = SpeakerStatus {
            mode: None,
            ..on(1)
        };
        assert!(plan(IoCommand::QueuePlus(Playerid(1)), Some(idle)).is_empty());
        assert!(plan(IoCommand::QueuePlus(Playerid(1)), None).is_empty());
        for (kind, skips) in [
            (SpeakerKind::KefStream800, true),
            (SpeakerKind::Beo, false),
            (SpeakerKind::KefLegacy, false),
        ] {
            let planned = plan_speaker_commands(
                &IoCommand::QueuePlus(Playerid(1)),
                Some(kind),
                Some(&on(1)),
                None,
                50,
                80,
                |v| v,
            );
            assert_eq!(!planned.is_empty(), skips, "{kind:?}");
        }
    }

    #[test]
    fn position_seeks_within_a_track_only() {
        let track = SpeakerStatus {
            duration_s: 240,
            ..on(30)
        };
        let seek = |secs, last: &SpeakerStatus| {
            plan(IoCommand::Position(Playerid(1), secs), Some(last.clone()))
        };
        assert_eq!(seek(95, &track), vec![SpeakerCommand::Seek(95)]);
        assert_eq!(seek(-3, &track), vec![SpeakerCommand::Seek(0)]);
        assert_eq!(seek(999, &track), vec![SpeakerCommand::Seek(240)]);

        let radio = SpeakerStatus {
            live: true,
            ..track.clone()
        };
        assert!(seek(95, &radio).is_empty(), "live radio");
        assert!(seek(95, &on(30)).is_empty(), "no duration");
        let stopped = SpeakerStatus {
            mode: None,
            ..track.clone()
        };
        assert!(seek(95, &stopped).is_empty(), "nothing playing");
        assert!(plan(IoCommand::Position(Playerid(1), 95), None).is_empty());
    }

    fn radio_status() -> SpeakerStatus {
        SpeakerStatus {
            mode: Some(Mode::Play),
            volume: 30,
            source: "radio".into(),
            title: "The The - Cognitive Dissident".into(),
            station_name: "Radio Paradise Main Mix".into(),
            cover_url: "http://static.example/rp.png".into(),
            live: true,
            station: Some(Arc::new(SpeakerStation {
                audiopath: "speaker:radio:1234abcd".into(),
                media: serde_json::json!({"path": "airable:x", "title": "Radio Paradise Main Mix"}),
            })),
            ..Default::default()
        }
    }

    fn standby() -> SpeakerStatus {
        SpeakerStatus {
            power: SpeakerPower::Standby,
            ..Default::default()
        }
    }

    #[test]
    fn a_playing_station_or_qobuz_item_becomes_the_last_played_item() {
        let station = last_played_from(&radio_status(), SpeakerKind::KefStream800).unwrap();
        assert_eq!(station.speaker_kind, "kef_stream800");
        assert_eq!(station.audiopath, "speaker:radio:1234abcd");
        assert_eq!(
            station.station, "Radio Paradise Main Mix",
            "the station, not the song"
        );
        assert!(station.title.is_empty() && station.is_station());
        assert_eq!(station.media["path"], "airable:x");

        // Without a separate station name, the title is the station.
        let naim = SpeakerStatus {
            title: "Radio Paradise - Main Mix".into(),
            station_name: String::new(),
            ..radio_status()
        };
        assert_eq!(
            last_played_from(&naim, SpeakerKind::NaimStream800)
                .unwrap()
                .station,
            "Radio Paradise - Main Mix"
        );

        let track = SpeakerStatus {
            track_path: "qobuz:/track?id=T1".into(),
            ..playing_status()
        };
        let item = last_played_from(&track, SpeakerKind::NaimStream800).unwrap();
        assert_eq!(item.audiopath, "qobuz:track:T1");
        assert_eq!(item.title, "Hey Jude");
        assert!(!item.is_station());
        assert_eq!(item.media["path"], "qobuz:/track?id=T1");
        // A KEF reports the track under its airable service; it is kept as the same item,
        // which the KEF finds under airable again when it is replayed.
        let kef_track = SpeakerStatus {
            track_path: "airable:https://1000000000.airable.io/id/qobuz/track/T1".into(),
            ..playing_status()
        };
        let item = last_played_from(&kef_track, SpeakerKind::KefStream800).unwrap();
        assert_eq!(item.audiopath, "qobuz:track:T1");
        assert_eq!(item.media["path"], "qobuz:/track?id=T1");
        assert!(
            last_played_from(&track, SpeakerKind::KefLegacy).is_none(),
            "a KEF LSX does not play Qobuz items"
        );

        // Only what plays: paused, stopped, standby and plain tracks are not kept.
        let paused = SpeakerStatus {
            mode: Some(Mode::Pause),
            ..radio_status()
        };
        assert!(last_played_from(&paused, SpeakerKind::KefStream800).is_none());
        assert!(last_played_from(&standby(), SpeakerKind::KefStream800).is_none());
        assert!(last_played_from(&playing_status(), SpeakerKind::KefStream800).is_none());
    }

    #[test]
    fn play_on_a_sleeping_speaker_plays_its_last_item_again() {
        let station = last_played_from(&radio_status(), SpeakerKind::NaimStream800).unwrap();
        let play = IoCommand::Play(Playerid(1), None);
        let planned = |kind, last: SpeakerStatus, item: &LastPlayed| {
            plan_speaker_commands(&play, Some(kind), Some(&last), Some(item), 50, 100, |v| v)
        };
        assert_eq!(
            planned(SpeakerKind::NaimStream800, standby(), &station),
            vec![SpeakerCommand::PlayStation(Arc::new(station.media.clone()))]
        );
        let track = SpeakerStatus {
            track_path: "qobuz:/track?id=T1".into(),
            ..playing_status()
        };
        let item = last_played_from(&track, SpeakerKind::NaimStream800).unwrap();
        assert_eq!(
            planned(SpeakerKind::NaimStream800, standby(), &item),
            vec![SpeakerCommand::PlayItem(Arc::new(item.media.clone()))]
        );
        // Saved from another kind of speaker: wake and play as before.
        assert_eq!(
            planned(SpeakerKind::KefStream800, standby(), &station),
            vec![SpeakerCommand::Power(true), SpeakerCommand::Play]
        );
        // Awake: play resumes what the speaker has.
        assert_eq!(
            planned(SpeakerKind::NaimStream800, on(20), &station),
            vec![SpeakerCommand::Play]
        );
    }

    #[test]
    fn a_sleeping_speaker_shows_the_station_it_played_last() {
        with_zone_config(|| {
            let (events, mut rx) = broadcast::channel(8);
            let mut registry = ZoneRegistry::new();
            let kind = Some(SpeakerKind::KefStream800);
            let publish = |status: &SpeakerStatus, registry: &mut ZoneRegistry| {
                publish_speaker_status(
                    Playerid(2),
                    status,
                    kind,
                    registry,
                    &[],
                    "504F94000002",
                    "http://10.0.0.2:7091",
                    &events,
                )
            };
            publish(&radio_status(), &mut registry);
            let stored = ZoneConfig::get().players[0].last_played.clone().unwrap();
            assert_eq!(stored.station, "Radio Paradise Main Mix");
            rx.try_recv().expect("playing");

            publish(&standby(), &mut registry);
            let IoEvent::State(state) = rx.try_recv().expect("standby") else {
                panic!("expected state event");
            };
            assert_eq!(state.power, "off");
            assert_eq!(state.mode, Mode::Stop);
            assert_eq!(state.station, "Radio Paradise Main Mix");
            assert_eq!(state.audiopath, "speaker:radio:1234abcd");
            assert!(state.cover_url.contains("/cors-proxy?url="));
            // What Status answers an app that connects now: the station, not an idle shell
            // rebuilt from the backends.
            let snapshot = registry.snapshot(Playerid(2));
            assert_eq!(snapshot.station, "Radio Paradise Main Mix");
            assert!(!super::super::status::needs_backend_refresh(
                &registry,
                Playerid(2),
                &snapshot
            ));

            // A zone bound to another kind of speaker since then shows nothing.
            publish_speaker_status(
                Playerid(2),
                &standby(),
                Some(SpeakerKind::NaimStream800),
                &mut registry,
                &[],
                "504F94000002",
                "http://10.0.0.2:7091",
                &events,
            );
            let IoEvent::State(state) = rx.try_recv().expect("other kind") else {
                panic!("expected state event");
            };
            assert!(state.station.is_empty() && state.title.is_empty());
        });
    }
}
