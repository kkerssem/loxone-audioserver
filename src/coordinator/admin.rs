//! Admin page commands: set a zone's speaker and Cast device, take in a fresh speaker browse.
//! Both answer with the same report as `audio/cfg/diagnosis`, so the page shows the result.

use tokio::sync::broadcast;
use tracing::info;

use crate::{
    cast::CastPlaybackManager,
    config::{ZoneBinding, ZoneConfig},
    loxone_config::ZoneDescriptor,
    player_state::Playerid,
    remote::IoEvent,
    speaker::{SpeakerKind, SpeakerManager},
    zone_registry::ZoneRegistry,
};

use super::{cast::release_cast_zone, speaker::sync_speakers};

/// Check a binding from the admin page against the Loxone zones; returns it normalized.
pub(crate) fn validate_binding(
    zones: &[ZoneDescriptor],
    player_id: usize,
    binding: &ZoneBinding,
) -> Result<ZoneBinding, String> {
    if !zones.iter().any(|z| z.player_id == player_id) {
        return Err(format!(
            "zone {player_id} is not in the Loxone configuration"
        ));
    }
    let binding = binding.normalized();
    if let Some(kind) = &binding.speaker_kind {
        kind.parse::<SpeakerKind>()
            .map_err(|_| format!("unknown speaker type {kind:?}"))?;
    }
    if binding.speaker_host.is_some()
        && binding.speaker_id.is_none()
        && binding.speaker_kind.is_none()
    {
        return Err("a speaker address needs a speaker type".into());
    }
    Ok(binding)
}

/// Save the zone's binding and apply it: rebind the speaker poll, and stop Cast radio that
/// plays on a Cast device the zone no longer uses.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn set_zone_binding(
    player_id: usize,
    binding: ZoneBinding,
    speakers: &mut SpeakerManager,
    discovered: &[crate::speaker::DiscoveredSpeaker],
    cast_manager: &mut CastPlaybackManager,
    registry: &mut ZoneRegistry,
    zones: &[ZoneDescriptor],
    audioserver_serial: &str,
    cover_proxy_base: &str,
    events: &broadcast::Sender<IoEvent>,
) -> Result<(), String> {
    let binding = validate_binding(zones, player_id, &binding)?;
    let before = ZoneConfig::get().binding(player_id);
    ZoneConfig::set_binding(player_id, &binding).map_err(|e| e.to_string())?;
    sync_speakers(speakers, discovered);
    if before.cast_device_id != binding.cast_device_id && cast_manager.zone_is_radio(player_id) {
        let playerid = Playerid(player_id);
        cast_manager.stop_zone(playerid).await.ok();
        release_cast_zone(
            playerid,
            registry,
            zones,
            audioserver_serial,
            cover_proxy_base,
            events,
        );
    }
    info!(
        player_id,
        speaker_id = binding.speaker_id.as_deref().unwrap_or(""),
        speaker_host = binding.speaker_host.as_deref().unwrap_or(""),
        cast_device_id = binding.cast_device_id.as_deref().unwrap_or(""),
        "zone binding changed"
    );
    Ok(())
}

/// Choose the speaker Qobuz is browsed through (`None`: automatic) and save it. Only a speaker
/// that a zone uses and that can browse Qobuz can be chosen.
pub(crate) fn set_qobuz_browse_speaker(
    speakers: &SpeakerManager,
    speaker_id: Option<String>,
) -> Result<(), String> {
    let speaker_id = speaker_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
    if let Some(id) = &speaker_id {
        match speakers.kind_of_speaker(id) {
            Some(kind) if kind.browses_qobuz() => {}
            Some(kind) => return Err(format!("a {} speaker cannot browse Qobuz", kind.as_str())),
            None => return Err(format!("speaker {id} is not used by a zone")),
        }
    }
    ZoneConfig::update(|cfg| {
        cfg.qobuz_browse_speaker = speaker_id.clone();
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    info!(
        speaker_id = speaker_id.as_deref().unwrap_or("automatic"),
        "qobuz browse speaker changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zones() -> Vec<ZoneDescriptor> {
        vec![ZoneDescriptor {
            player_id: 6,
            uuid: "u6".into(),
            name: "Study".into(),
        }]
    }

    #[tokio::test]
    async fn only_a_bound_speaker_that_browses_qobuz_can_be_chosen() {
        use crate::speaker::{
            binding::ZoneSpeakerTarget,
            fake::{self, FakeSpeaker},
            SpeakerStatus,
        };
        let _config = crate::config::AudioserverConfigFile::lock_for_test();
        let fake_speaker = FakeSpeaker::with_status(SpeakerStatus::default());
        let (tx, _rx) = tokio::sync::mpsc::channel(16);
        let mut speakers = SpeakerManager::with_connector(
            tx,
            fake::connector(&fake_speaker),
            crate::speaker::manager::PollTiming::default(),
        );
        let target = |player_id, id: &str, kind| ZoneSpeakerTarget {
            player_id,
            speaker_id: id.into(),
            kind,
            host: id.into(),
        };
        speakers.sync(&[
            target(1, "kef", SpeakerKind::KefStream800),
            target(6, "lsx", SpeakerKind::KefLegacy),
        ]);

        set_qobuz_browse_speaker(&speakers, Some(" kef ".into())).unwrap();
        assert_eq!(
            ZoneConfig::get().qobuz_browse_speaker.as_deref(),
            Some("kef")
        );
        let err = set_qobuz_browse_speaker(&speakers, Some("lsx".into())).unwrap_err();
        assert!(err.contains("kef_legacy"), "{err}");
        let err = set_qobuz_browse_speaker(&speakers, Some("other".into())).unwrap_err();
        assert!(err.contains("not used by a zone"), "{err}");
        assert_eq!(
            ZoneConfig::get().qobuz_browse_speaker.as_deref(),
            Some("kef"),
            "a refused choice changes nothing"
        );
        set_qobuz_browse_speaker(&speakers, Some(String::new())).unwrap();
        assert_eq!(ZoneConfig::get().qobuz_browse_speaker, None);
    }

    #[test]
    fn a_binding_for_an_unknown_zone_is_refused() {
        let err = validate_binding(&zones(), 7, &ZoneBinding::default()).unwrap_err();
        assert!(err.contains("zone 7"), "{err}");
    }

    #[test]
    fn an_unknown_speaker_type_is_refused() {
        let binding = ZoneBinding {
            speaker_host: Some("10.0.0.30".into()),
            speaker_kind: Some("sonos".into()),
            ..Default::default()
        };
        let err = validate_binding(&zones(), 6, &binding).unwrap_err();
        assert!(err.contains("sonos"), "{err}");
    }

    #[test]
    fn an_address_without_a_type_is_refused() {
        let binding = ZoneBinding {
            speaker_host: Some("10.0.0.30".into()),
            ..Default::default()
        };
        assert!(validate_binding(&zones(), 6, &binding).is_err());
        // With a discovered speaker id the address only overrides where to reach it.
        let binding = ZoneBinding {
            speaker_id: Some("84:17:15:00:00:01".into()),
            speaker_host: Some("10.0.0.30".into()),
            ..Default::default()
        };
        assert!(validate_binding(&zones(), 6, &binding).is_ok());
    }

    #[test]
    fn blank_fields_are_cleared() {
        let binding = ZoneBinding {
            speaker_id: Some(" ".into()),
            cast_device_id: Some(" cast-6 ".into()),
            ..Default::default()
        };
        let ok = validate_binding(&zones(), 6, &binding).unwrap();
        assert_eq!(ok.speaker_id, None);
        assert_eq!(ok.cast_device_id.as_deref(), Some("cast-6"));
    }
}
