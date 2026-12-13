//! airable radio stations found through a KEF's own radio search: an extra section of the
//! App's TuneIn search (the App shows every section of a TuneIn answer). A hit plays on a
//! zone with a KEF (W2) or B&O speaker, by its airable id; elsewhere it does not play, as
//! airable's stream links work only for a speaker logged into airable.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::player_state::Playerid;
use crate::remote::{BrowseResultItem, GlobalSearchCategory, IoCommand, FILE_TYPE_TRACK};
use crate::speaker::{airable_station_media, RadioHit, AIRABLE_KIND};

/// Audiopath of an airable radio station: `airable:radio:<id>`.
pub const AUDIOPATH_PREFIX: &str = "airable:radio:";

/// Search-result key and section title in the App.
pub const SECTION_CAPTION: &str = "airable";

pub fn audiopath(id: &str) -> String {
    format!("{AUDIOPATH_PREFIX}{id}")
}

/// The airable station id of an audiopath (`airable:radio:<digits>`).
pub fn station_id(audiopath: &str) -> Option<&str> {
    audiopath
        .trim()
        .strip_prefix(AUDIOPATH_PREFIX)
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// The airable station in a play command's path (`serviceplay`/`playurl` rest): the segment
/// that is an airable audiopath, URL-decoded.
pub fn station_in_play_path(rest: &str) -> Option<String> {
    rest.split('/').find_map(|segment| {
        let decoded = urlencoding::decode(segment).ok()?;
        station_id(&decoded).map(String::from)
    })
}

/// Hits remembered for a later room favorite of one (name and logo); a long search history
/// is dropped, not grown.
const REMEMBERED_HITS: usize = 200;

fn hits() -> &'static Mutex<HashMap<String, RadioHit>> {
    static HITS: OnceLock<Mutex<HashMap<String, RadioHit>>> = OnceLock::new();
    HITS.get_or_init(Default::default)
}

/// Remember search hits, so a favorite added from one shows its name and logo.
pub fn remember(found: &[RadioHit]) {
    let mut hits = hits().lock().expect("airable hits lock");
    if hits.len() + found.len() > REMEMBERED_HITS {
        hits.clear();
    }
    for hit in found {
        hits.insert(hit.id.clone(), hit.clone());
    }
}

/// A station seen in a search, by its audiopath.
pub fn known_station(audiopath: &str) -> Option<RadioHit> {
    let id = station_id(audiopath)?;
    hits().lock().expect("airable hits lock").get(id).cloned()
}

/// Play airable station `id` on the zone's speaker (a KEF or B&O; refused elsewhere).
pub fn play_command(player_id: Playerid, id: &str) -> IoCommand {
    IoCommand::PlaySpeakerStation {
        player_id,
        kind: AIRABLE_KIND.to_string(),
        media: airable_station_media(id),
    }
}

/// A search hit as the App shows a TuneIn station.
pub fn station_item(hit: &RadioHit, slot: usize) -> BrowseResultItem {
    BrowseResultItem {
        id: hit.id.clone(),
        name: hit.name.clone(),
        audiopath: Some(audiopath(&hit.id)),
        station: Some(hit.name.clone()),
        title: Some(hit.name.clone()),
        coverurl: hit.icon.clone(),
        thumbnail: hit.icon.clone(),
        r#type: FILE_TYPE_TRACK,
        slot,
        content_type: Some("Playlists".into()),
        ..Default::default()
    }
}

/// The search section of `hits` (no "show more": the few hits are all there is).
pub fn search_category(hits: &[RadioHit]) -> GlobalSearchCategory {
    let items: Vec<_> = hits
        .iter()
        .enumerate()
        .map(|(i, hit)| station_item(hit, i))
        .collect();
    GlobalSearchCategory {
        caption: SECTION_CAPTION.into(),
        count: items.len(),
        total_items: items.len(),
        link: String::new(),
        items,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str) -> RadioHit {
        RadioHit {
            id: id.into(),
            name: "NPO Radio 2".into(),
            icon: Some("http://static.airable.io/48/38/271042.png".into()),
        }
    }

    #[test]
    fn audiopaths_name_the_station() {
        assert_eq!(
            audiopath("1649039696902036"),
            "airable:radio:1649039696902036"
        );
        assert_eq!(
            station_id("airable:radio:1649039696902036"),
            Some("1649039696902036")
        );
        for other in ["airable:radio:", "airable:radio:x1", "tunein:station:s9483"] {
            assert_eq!(station_id(other), None, "{other}");
        }
    }

    #[test]
    fn a_play_path_names_its_station() {
        assert_eq!(
            station_in_play_path("radio/noUser/airable%3Aradio%3A42/noshuffle").as_deref(),
            Some("42")
        );
        assert_eq!(
            station_in_play_path("airable:radio:42").as_deref(),
            Some("42")
        );
        assert_eq!(station_in_play_path("tunein:station:s9483"), None);
    }

    #[test]
    fn remembered_hits_name_a_favorite() {
        remember(&[hit("777001")]);
        let known = known_station("airable:radio:777001").expect("remembered");
        assert_eq!(known.name, "NPO Radio 2");
        assert!(known_station("airable:radio:777002").is_none());
    }

    #[test]
    fn hits_become_a_station_section() {
        let section = search_category(&[hit("42"), hit("43")]);
        assert_eq!(section.caption, "airable");
        assert_eq!(section.count, 2);
        let item = &section.items[1];
        assert_eq!(item.audiopath.as_deref(), Some("airable:radio:43"));
        assert_eq!(item.station.as_deref(), Some("NPO Radio 2"));
        assert_eq!(item.coverurl, hit("43").icon);
        assert_eq!(item.r#type, FILE_TYPE_TRACK);
        assert_eq!(item.slot, 1);
        assert!(section.link.is_empty());
    }
}
