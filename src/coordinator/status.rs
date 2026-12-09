use crate::{
    cast::CastPlaybackManager,
    config::ZoneConfig,
    loxone_config::{LoxoneRuntimeState, ZoneDescriptor},
    player_state::{player_state_for_protocol, Mode, PlayerState, Playerid},
    zone_equalizer::{bands_to_settings_string, get_bands},
    zone_registry::{PlaybackSource, ZoneRegistry},
    zone_volume,
};
use tracing::debug;

use super::{apply_cover_proxy, cast};
use crate::radio;

pub(crate) fn seed_registry_from_status(registry: &mut ZoneRegistry, state: &PlayerState) {
    let source = if radio::is_radio_audiopath(&state.audiopath) {
        PlaybackSource::CastRadio {
            station_id: state.audiopath.clone(),
        }
    } else if matches!(state.mode, Mode::Play | Mode::Pause) && !state.title.is_empty() {
        PlaybackSource::External
    } else {
        PlaybackSource::Idle
    };
    let _ = registry.commit_state(state.clone(), source);
}

pub(crate) async fn all_player_states(
    registry: &mut ZoneRegistry,
    zones: &[ZoneDescriptor],
    runtime: &LoxoneRuntimeState,
    audioserver_serial: &str,
    cover_proxy_base: &str,
    cast_manager: &CastPlaybackManager,
) -> Vec<PlayerState> {
    let mut player_ids: Vec<usize> = if !zones.is_empty() {
        zones.iter().map(|z| z.player_id).collect()
    } else if let Ok(qcfg) = ZoneConfig::load() {
        qcfg.players.iter().map(|p| p.player_id).collect()
    } else {
        vec![1]
    };
    if player_ids.is_empty() {
        player_ids.push(1);
    }
    let mut states = Vec::new();
    for id in player_ids {
        states.push(
            zone_status(
                Playerid(id),
                registry,
                zones,
                runtime,
                audioserver_serial,
                cover_proxy_base,
                cast_manager,
            )
            .await,
        );
    }
    states
}

/// Budget for one zone's state in `IoCommand::Statuses`.
pub(crate) const ZONE_STATUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// A stopped zone that shows nothing: the registry slot is empty, so Status asks the backends.
/// A sleeping speaker's zone that shows its last station has a `station` but no `title`; it is
/// not empty, and refreshing it would replace the station with an idle shell.
pub(crate) fn needs_backend_refresh(
    registry: &ZoneRegistry,
    playerid: Playerid,
    state: &PlayerState,
) -> bool {
    state.title.is_empty()
        && state.station.is_empty()
        && matches!(state.mode, Mode::Stop)
        && !registry.is_cast_owned(playerid)
}

/// One zone's state for `Status`: the registry snapshot, or, while its slot is empty, what the
/// backends report (which seeds the registry).
pub(crate) async fn zone_status(
    playerid: Playerid,
    registry: &mut ZoneRegistry,
    zones: &[ZoneDescriptor],
    runtime: &LoxoneRuntimeState,
    audioserver_serial: &str,
    cover_proxy_base: &str,
    cast_manager: &CastPlaybackManager,
) -> PlayerState {
    let mut state = registry.snapshot(playerid);
    if needs_backend_refresh(registry, playerid, &state) {
        state = refresh_zone_from_backends(
            playerid,
            zones,
            runtime,
            audioserver_serial,
            cover_proxy_base,
            cast_manager,
        )
        .await;
        seed_registry_from_status(registry, &state);
    } else {
        apply_cover_proxy(&mut state, Some(cover_proxy_base));
    }
    state
}

/// Cold-start seed: poll the Cast manager when the registry slot is empty.
pub(crate) async fn refresh_zone_from_backends(
    playerid: Playerid,
    zones: &[ZoneDescriptor],
    runtime: &LoxoneRuntimeState,
    audioserver_serial: &str,
    cover_proxy_base: &str,
    cast_manager: &CastPlaybackManager,
) -> PlayerState {
    if let Some(state) = cast::cast_radio_player_state_for_status(
        playerid,
        cast_manager,
        zones,
        runtime,
        audioserver_serial,
        cover_proxy_base,
    ) {
        return state;
    }

    let zone_name = zones
        .iter()
        .find(|z| z.player_id == playerid.0)
        .map(|z| z.name.as_str());
    let mut idle = player_state_for_protocol(playerid, zone_name, Some(audioserver_serial));
    idle.equalizer_settings = bands_to_settings_string(&get_bands(playerid));
    idle.volume = zone_volume::display_volume(playerid);

    let configured = ZoneConfig::with_player(playerid.0, |p| p.is_playback_configured());
    if configured != Some(true) {
        debug!(
            player_id = playerid.0,
            "zone offline — no playback backend mapped"
        );
    }
    apply_cover_proxy(&mut idle, Some(cover_proxy_base));
    idle
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player_state::{Mode, Playerid};
    use crate::zone_registry::ZoneRegistry;

    #[test]
    fn a_sleeping_zone_showing_its_last_station_is_not_refreshed() {
        let registry = ZoneRegistry::new();
        let empty = PlayerState::idle(Playerid(1));
        assert!(needs_backend_refresh(&registry, Playerid(1), &empty));
        // A station from the speaker's own app: the last played item has a station, no title.
        let station = PlayerState {
            station: "Radio 538".into(),
            power: "off".into(),
            ..empty.clone()
        };
        assert!(!needs_backend_refresh(&registry, Playerid(1), &station));
        let track = PlayerState {
            title: "Song".into(),
            ..empty
        };
        assert!(!needs_backend_refresh(&registry, Playerid(1), &track));
    }

    #[test]
    fn seed_registry_from_status_sets_external_source_for_playing() {
        let mut registry = ZoneRegistry::new();
        let state = PlayerState {
            playerid: Playerid(1),
            mode: Mode::Play,
            title: "Song".into(),
            audiopath: "airplay".into(),
            ..Default::default()
        };
        seed_registry_from_status(&mut registry, &state);
        assert_eq!(registry.snapshot(Playerid(1)).title, "Song");
    }

    #[test]
    fn seed_registry_from_status_sets_cast_for_radio_audiopath() {
        let mut registry = ZoneRegistry::new();
        let state = PlayerState {
            playerid: Playerid(3),
            mode: Mode::Play,
            title: "FM".into(),
            audiopath: "tunein:station:9".into(),
            ..Default::default()
        };
        seed_registry_from_status(&mut registry, &state);
        assert!(registry.is_cast_owned(Playerid(3)));
    }
}
