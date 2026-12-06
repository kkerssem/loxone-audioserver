//! Zone transport dispatch (play / pause / volume …): Cast radio sessions first, then the
//! zone's speaker backend. Zones without either ignore playback commands, but still keep
//! their Loxone volume (persisted and published) so the slider does not snap back.

use crate::{
    cast::CastPlaybackManager,
    config::ZoneConfig,
    loxone_config::ZoneDescriptor,
    player_state::Playerid,
    radio::is_radio_audiopath,
    remote::IoCommand,
    speaker::{SpeakerCommand, SpeakerManager},
    zone_registry::{PlaybackSource, ZoneRegistry, ZoneUpdate},
    zone_transport::VolumeStep,
    zone_volume,
};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use super::{apply_zone_update, cast};
use crate::remote::IoEvent;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_transport(
    cmd: IoCommand,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    events: &broadcast::Sender<IoEvent>,
    cover_proxy_base: &str,
    cast_manager: &mut CastPlaybackManager,
    speaker_manager: &SpeakerManager,
    registry: &mut ZoneRegistry,
) -> anyhow::Result<()> {
    let Some(playerid) = command_player_id(&cmd) else {
        return Ok(());
    };

    if let IoCommand::Play(_, Some(opts)) = &cmd {
        if is_radio_audiopath(&opts.id) {
            if speaker_plays_radio(playerid, speaker_manager) {
                // The speaker plays the station on its UPnP renderer (Cast is only the fallback):
                // its polls show it.
                if cast_manager.zone_is_radio(playerid.0) {
                    cast_manager.stop_zone(playerid).await.ok();
                    cast::release_cast_zone(
                        playerid,
                        registry,
                        zones,
                        audioserver_serial,
                        cover_proxy_base,
                        events,
                    );
                }
                let media = serde_json::json!({ "audiopath": opts.id });
                speaker_manager
                    .command(playerid.0, SpeakerCommand::PlayStation(Arc::new(media)))?;
                return Ok(());
            }
            return play_cast_radio(
                playerid,
                &opts.id,
                zones,
                audioserver_serial,
                events,
                cover_proxy_base,
                cast_manager,
                registry,
            )
            .await;
        }
        // Only radio can be started from Loxone. Ignore anything else (e.g. a legacy
        // `qobuz:` room favourite) and leave any running radio session untouched.
        debug!(
            player_id = playerid.0,
            id = %opts.id,
            "play ignored: not a radio audiopath"
        );
        return Ok(());
    }

    if cast_manager.zone_is_radio(playerid.0) {
        match &cmd {
            IoCommand::Pause(_) => {
                if let Err(e) = cast_manager.transport_pause(playerid).await {
                    cast::reset_cast_zone_on_failure(
                        playerid,
                        "pause",
                        &e,
                        cast_manager,
                        registry,
                        zones,
                        audioserver_serial,
                        cover_proxy_base,
                        events,
                    );
                    return Ok(());
                }
            }
            IoCommand::Play(_, None) => {
                if let Err(e) = cast_manager.transport_play(playerid).await {
                    cast::reset_cast_zone_on_failure(
                        playerid,
                        "play",
                        &e,
                        cast_manager,
                        registry,
                        zones,
                        audioserver_serial,
                        cover_proxy_base,
                        events,
                    );
                    return Ok(());
                }
            }
            IoCommand::Volume(_, step) => {
                let level = match step {
                    VolumeStep::Absolute(l) => *l as u8,
                    VolumeStep::Delta(d) => {
                        let cur = cast_manager
                            .current_volume(playerid)
                            .map(|(level, muted)| if muted { 0 } else { level as i32 })
                            .or_else(|| {
                                zone_volume::get(playerid).map(|v| {
                                    if v.muted {
                                        0
                                    } else {
                                        v.level as i32
                                    }
                                })
                            })
                            .unwrap_or(zone_volume::DEFAULT_FALLBACK_LEVEL as i32);
                        (cur + d).clamp(0, 100) as u8
                    }
                };
                if let Err(e) = zone_volume::set_level(playerid, level) {
                    warn!(player_id = playerid.0, error = %e, "failed to persist cast volume");
                }
                if let Err(e) = cast_manager.transport_volume(playerid, level).await {
                    cast::reset_cast_zone_on_failure(
                        playerid,
                        "volume",
                        &e,
                        cast_manager,
                        registry,
                        zones,
                        audioserver_serial,
                        cover_proxy_base,
                        events,
                    );
                    return Ok(());
                }
            }
            _ => {}
        }
        cast::fanout_cast_radio_from_manager(
            playerid,
            cast_manager,
            registry,
            zones,
            audioserver_serial,
            cover_proxy_base,
            events,
        );
        return Ok(());
    }

    if speaker_manager.is_bound(playerid.0) {
        super::speaker::run_speaker_transport(&cmd, playerid, speaker_manager);
        return Ok(());
    }

    if let IoCommand::Volume(_, step) = &cmd {
        let level = volume_target(*step, zone_volume::get(playerid).map(|v| v.level));
        // Saved first (here, not in the registry, which stays free of I/O): a level that was
        // not kept is not shown, or the next state would jump back to the stored one.
        if let Err(e) = zone_volume::set(playerid, level, false) {
            warn!(player_id = playerid.0, error = %e, "failed to persist zone volume");
            return Ok(());
        }
        apply_zone_update(
            registry,
            ZoneUpdate::SetVolume {
                player_id: playerid,
                level,
                muted: false,
            },
            events,
        );
        return Ok(());
    }

    debug!(
        player_id = playerid.0,
        "transport ignored: no backend for zone"
    );
    Ok(())
}

/// Play a radio station on the zone's Cast device.
#[allow(clippy::too_many_arguments)]
async fn play_cast_radio(
    playerid: Playerid,
    audiopath: &str,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    events: &broadcast::Sender<IoEvent>,
    cover_proxy_base: &str,
    cast_manager: &mut CastPlaybackManager,
    registry: &mut ZoneRegistry,
) -> anyhow::Result<()> {
    cast_manager.stop_zone(playerid).await.ok();
    let _ = registry.apply(ZoneUpdate::SetSource {
        player_id: playerid,
        source: PlaybackSource::CastRadio {
            station_id: audiopath.to_string(),
        },
    });
    let zone_name = cast::zone_name_for(zones, playerid.0);
    let state = match cast_manager.play_radio(playerid, audiopath, zones).await {
        Ok(state) => state,
        Err(e) => {
            // Not playing after all: give the zone back, or the speaker's own playback would
            // stay hidden behind a Cast session that never started.
            cast::release_cast_zone(
                playerid,
                registry,
                zones,
                audioserver_serial,
                cover_proxy_base,
                events,
            );
            return Err(e);
        }
    };
    cast::fanout_cast_radio_state(
        registry,
        state,
        zone_name,
        audioserver_serial,
        cover_proxy_base,
        events,
    );
    Ok(())
}

/// The zone's speaker could not play a station over UPnP (an HLS stream, a renderer that did
/// not start it): play it on the zone's Cast device instead, when it has one.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn speaker_radio_failed(
    playerid: Playerid,
    audiopath: &str,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    events: &broadcast::Sender<IoEvent>,
    cover_proxy_base: &str,
    cast_manager: &mut CastPlaybackManager,
    registry: &mut ZoneRegistry,
) {
    if !zone_has_cast(playerid) {
        return;
    }
    info!(
        player_id = playerid.0,
        "radio not played by the speaker; playing it through cast"
    );
    if let Err(e) = play_cast_radio(
        playerid,
        audiopath,
        zones,
        audioserver_serial,
        events,
        cover_proxy_base,
        cast_manager,
        registry,
    )
    .await
    {
        warn!(player_id = playerid.0, error = %e, "cast radio fallback failed");
    }
}

fn zone_has_cast(playerid: Playerid) -> bool {
    ZoneConfig::with_player(playerid.0, |p| p.is_cast_configured()).unwrap_or(false)
}

/// Zone a transport command targets (`None` for non-transport commands).
pub(crate) fn command_player_id(cmd: &IoCommand) -> Option<Playerid> {
    match cmd {
        IoCommand::Play(id, _)
        | IoCommand::Pause(id)
        | IoCommand::Volume(id, _)
        | IoCommand::QueuePlus(id)
        | IoCommand::QueueMinus(id)
        | IoCommand::Position(id, _)
        | IoCommand::Repeat(id, _)
        | IoCommand::Shuffle(id, _) => Some(*id),
        _ => None,
    }
}

/// New 0–100 level for a Loxone volume step, from the stored level (or the default).
fn volume_target(step: VolumeStep, stored: Option<u8>) -> u8 {
    let current = i32::from(stored.unwrap_or(zone_volume::DEFAULT_FALLBACK_LEVEL));
    match step {
        VolumeStep::Absolute(level) => level,
        VolumeStep::Delta(delta) => current + delta,
    }
    .clamp(0, 100) as u8
}

/// Whether radio for this zone plays on its speaker (every kind has a UPnP renderer) rather
/// than a Cast device. A bound speaker comes first; what it cannot play falls back to Cast
/// ([`speaker_radio_failed`]).
fn speaker_plays_radio(playerid: Playerid, speaker_manager: &SpeakerManager) -> bool {
    speaker_manager.kind(playerid.0).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AudioserverConfigFile;
    use crate::player_state::Playerid;
    use crate::remote::PlayOpts;
    use tokio::sync::mpsc;

    /// Run `handle_transport` once against a fresh registry, holding the config test lock.
    fn run_transport(
        cmd: IoCommand,
        registry: &mut ZoneRegistry,
        events: &broadcast::Sender<IoEvent>,
    ) {
        AudioserverConfigFile::with_test_cache(AudioserverConfigFile::default(), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (cast_tx, _cast_rx) = mpsc::channel(4);
                let mut cast_manager = CastPlaybackManager::new(cast_tx);
                let (speaker_tx, _speaker_rx) = mpsc::channel(4);
                let speaker_manager = SpeakerManager::new(speaker_tx);
                handle_transport(
                    cmd,
                    &[],
                    "504F94FF1BB3",
                    events,
                    "http://127.0.0.1:7091",
                    &mut cast_manager,
                    &speaker_manager,
                    registry,
                )
                .await
                .unwrap();
            });
        });
    }

    #[test]
    fn volume_without_backend_is_persisted_and_published() {
        let (events, mut rx) = broadcast::channel(8);
        let mut registry = ZoneRegistry::new();
        run_transport(
            IoCommand::Volume(Playerid(2), VolumeStep::Absolute(42)),
            &mut registry,
            &events,
        );
        match rx.try_recv().expect("audio_event") {
            IoEvent::State(state) => assert_eq!(state.volume, 42.0),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(registry.snapshot(Playerid(2)).volume, 42.0);
    }

    #[test]
    fn non_radio_play_leaves_a_radio_zone_untouched() {
        let (events, mut rx) = broadcast::channel(8);
        let mut registry = ZoneRegistry::new();
        let radio = PlaybackSource::CastRadio {
            station_id: "tunein:station:s1".into(),
        };
        registry.apply(ZoneUpdate::SetSource {
            player_id: Playerid(4),
            source: radio.clone(),
        });
        run_transport(
            IoCommand::Play(
                Playerid(4),
                Some(PlayOpts {
                    id: "qobuz:track:1".into(),
                }),
            ),
            &mut registry,
            &events,
        );
        assert_eq!(registry.source(Playerid(4)), radio);
        assert!(rx.try_recv().is_err(), "nothing published");
    }

    #[test]
    fn volume_target_applies_steps_and_clamps() {
        assert_eq!(volume_target(VolumeStep::Delta(3), Some(40)), 43);
        assert_eq!(volume_target(VolumeStep::Delta(-50), Some(40)), 0);
        assert_eq!(volume_target(VolumeStep::Absolute(120), Some(40)), 100);
        assert_eq!(
            volume_target(VolumeStep::Delta(1), None),
            zone_volume::DEFAULT_FALLBACK_LEVEL + 1
        );
    }

    fn radio_play(player: usize, id: &str) -> IoCommand {
        IoCommand::Play(Playerid(player), Some(PlayOpts { id: id.into() }))
    }

    #[test]
    fn a_failed_cast_radio_play_gives_the_zone_back() {
        // No cast_device_id: the Cast play fails, and the zone must not stay Cast-owned
        // (that would hide the speaker's own playback).
        AudioserverConfigFile::with_test_cache(AudioserverConfigFile::default(), || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let (events, _rx) = broadcast::channel(8);
                let mut registry = ZoneRegistry::new();
                let (cast_tx, _cast_rx) = mpsc::channel(4);
                let mut cast_manager = CastPlaybackManager::new(cast_tx);
                let (speaker_tx, _speaker_rx) = mpsc::channel(4);
                let speaker_manager = SpeakerManager::new(speaker_tx);
                let result = handle_transport(
                    radio_play(3, "radio://example.org/live"),
                    &[],
                    "504F94000002",
                    &events,
                    "http://127.0.0.1:7091",
                    &mut cast_manager,
                    &speaker_manager,
                    &mut registry,
                )
                .await;
                assert!(result.is_err());
                assert!(!registry.is_cast_owned(Playerid(3)));
            });
        });
    }

    #[tokio::test]
    async fn radio_goes_to_the_zones_speaker_even_with_a_cast_device() {
        use crate::speaker::{
            binding::ZoneSpeakerTarget, fake, fake::FakeSpeaker, manager::PollTiming, SpeakerKind,
            SpeakerStatus,
        };
        use std::time::Duration;

        let _config = AudioserverConfigFile::lock_for_test();
        // Cast is only the fallback for what the speaker's renderer cannot play.
        AudioserverConfigFile::reset_cache_for_test(AudioserverConfigFile {
            audioserver: crate::config::ZoneConfigBody {
                players: vec![crate::config::PlayerMapping {
                    player_id: 5,
                    cast_device_id: Some("cast-5".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let fake_speaker = FakeSpeaker::with_status(SpeakerStatus::default());
        let (tx, mut rx) = mpsc::channel(16);
        let mut manager = SpeakerManager::with_connector(
            tx,
            fake::connector(&fake_speaker),
            PollTiming {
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
            player_id: 5,
            speaker_id: "muso".into(),
            kind: SpeakerKind::NaimStream800,
            host: "10.0.0.9".into(),
        }]);
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();

        let (events, _events_rx) = broadcast::channel(8);
        let mut registry = ZoneRegistry::new();
        let (cast_tx, _cast_rx) = mpsc::channel(4);
        let mut cast_manager = CastPlaybackManager::new(cast_tx);
        handle_transport(
            radio_play(5, "tunein:station:s2611"),
            &[],
            "504F94000002",
            &events,
            "http://127.0.0.1:7091",
            &mut cast_manager,
            &manager,
            &mut registry,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while fake_speaker.commands().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            fake_speaker.commands(),
            [SpeakerCommand::PlayStation(Arc::new(
                serde_json::json!({"audiopath": "tunein:station:s2611"})
            ))]
        );
        assert!(!registry.is_cast_owned(Playerid(5)));
    }
}
