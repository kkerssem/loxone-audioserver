//! A zone's queue: the Qobuz album or playlist its speaker plays from.
//!
//! The speakers keep no queue the audioserver can read, but while one plays a list the
//! audioserver started, it names that list (`mediaRoles.path`) and the track that plays
//! (`trackRoles.path`), and the track is one of the list's rows (LS60 and Mu-so, 2026-12-06).
//! So the list's rows are the queue, and the playing row is found by its track. With shuffle on,
//! the speaker plays the rows in an order it does not report: the queue stays in list order,
//! only the playing row is marked.
//!
//! Written by the coordinator task only (from [`SpeakerEvent::Queue`] and speaker polls); read
//! by the 7091 / 7095 `getqueue` and `queue/play` handlers.
//!
//! [`SpeakerEvent::Queue`]: crate::speaker::SpeakerEvent::Queue

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

use crate::qobuz;

/// One track of a zone's queue.
#[derive(Clone, Debug, PartialEq)]
struct QueueRow {
    /// Where the row sits in the speaker's list (what `itemInContainer` plays from).
    position: usize,
    /// `qobuz:track:<id>`.
    track: String,
    /// Stable id the App sends back in `queue/play` and matches against `audio_event.qid`.
    unique_id: String,
    title: String,
    artist: String,
    album: String,
    duration: u32,
    cover_url: String,
}

#[derive(Debug, Default)]
struct ZoneQueue {
    list_path: String,
    rows: Vec<QueueRow>,
    /// Index into `rows` of the track that plays.
    current: Option<usize>,
    shuffle: bool,
}

static QUEUES: LazyLock<Mutex<HashMap<usize, ZoneQueue>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The queue's view of a Loxone track: what the App's queue panel accepts (`spotify:track:`).
fn wire_audiopath(track: &str) -> String {
    track.replacen("qobuz:", "spotify:", 1)
}

/// 12 lowercase hex characters (the App's `unique_id` schema), the same for the same row of the
/// same list every time the list is read (FNV-1a).
fn unique_id(list_path: &str, position: usize, track: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in list_path
        .bytes()
        .chain(position.to_le_bytes())
        .chain(track.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:012x}", hash & 0xffff_ffff_ffff)
}

fn row_text<'a>(row: &'a Value, pointer: &str) -> &'a str {
    row.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

/// A speaker `getRows` row of the list as a queue row; `None` for a row that is no track.
fn queue_row(
    list_path: &str,
    position: usize,
    row: &Value,
    cover: &dyn Fn(&str) -> String,
) -> Option<QueueRow> {
    let track = qobuz::track_audiopath(row_text(row, "/path"))?;
    let icon = row_text(row, "/icon");
    Some(QueueRow {
        position,
        unique_id: unique_id(list_path, position, &track),
        title: row_text(row, "/title").to_string(),
        artist: row_text(row, "/mediaData/metaData/artist").to_string(),
        album: row_text(row, "/mediaData/metaData/album").to_string(),
        // A KEF gives each row's length (ms); a Naim does not.
        duration: row
            .pointer("/mediaData/resources/0/duration")
            .and_then(Value::as_u64)
            .map_or(0, |ms| (ms / 1000) as u32),
        cover_url: if icon.is_empty() {
            String::new()
        } else {
            cover(icon)
        },
        track,
    })
}

/// Make `rows` (the speaker's rows of `list_path`) the zone's queue; no rows clears it. `cover`
/// turns a cover URL into the one the App loads. Returns the queue's length.
pub fn set_list(
    player_id: usize,
    list_path: &str,
    rows: &[Value],
    cover: &dyn Fn(&str) -> String,
) -> usize {
    qobuz::remember_rows(rows);
    let rows: Vec<QueueRow> = rows
        .iter()
        .enumerate()
        .filter_map(|(position, row)| queue_row(list_path, position, row, cover))
        .collect();
    let Ok(mut queues) = QUEUES.lock() else {
        return 0;
    };
    let len = rows.len();
    if len == 0 {
        queues.remove(&player_id);
    } else {
        let shuffle = queues.get(&player_id).is_some_and(|q| q.shuffle);
        queues.insert(
            player_id,
            ZoneQueue {
                list_path: list_path.to_string(),
                rows,
                current: None,
                shuffle,
            },
        );
    }
    len
}

/// The zone's playing row for a poll that plays `track_path` from `list_path` (and remember
/// the speaker's shuffle): its index in the queue and its `unique_id`, for `audio_event`'s
/// `qindex` and `qid`. `None` while the zone has no queue for that list, or the track is not
/// in it.
pub fn observe(
    player_id: usize,
    list_path: &str,
    track_path: &str,
    shuffle: bool,
) -> Option<(u32, String)> {
    let mut queues = QUEUES.lock().ok()?;
    let queue = queues.get_mut(&player_id)?;
    queue.shuffle = shuffle;
    if list_path.is_empty() || queue.list_path != list_path {
        queue.current = None;
        return None;
    }
    let track = qobuz::track_audiopath(track_path)?;
    // A list can hold a track twice: keep the row that plays, else the first after it.
    let at = |i: &usize| queue.rows[*i].track == track;
    let start = queue.current.unwrap_or(0);
    let found = (start..queue.rows.len()).chain(0..start).find(at);
    queue.current = found;
    let index = found?;
    Some((index as u32, queue.rows[index].unique_id.clone()))
}

/// One page of the zone's queue as `getqueue` rows, the queue's length and its shuffle.
pub fn page(player_id: usize, start: usize, max_items: usize) -> (Vec<Value>, usize, bool) {
    let Ok(queues) = QUEUES.lock() else {
        return (Vec::new(), 0, false);
    };
    let Some(queue) = queues.get(&player_id) else {
        return (Vec::new(), 0, false);
    };
    let items = queue
        .rows
        .iter()
        .enumerate()
        .skip(start)
        .take(max_items)
        .map(|(qindex, row)| {
            json!({
                "qindex": qindex,
                "unique_id": row.unique_id,
                "audiopath": wire_audiopath(&row.track),
                "audiotype": 5,
                "user": qobuz::SERVICE_USER,
                "title": row.title,
                "artist": row.artist,
                "album": row.album,
                "duration": row.duration,
                "coverurl": row.cover_url,
                "station": "",
            })
        })
        .collect();
    (items, queue.rows.len(), queue.shuffle)
}

/// What a tapped queue row (`queue/play/{unique_id}`) plays: the zone's list (Loxone id), from
/// that row's track.
pub fn play_target(player_id: usize, unique_id: &str) -> Option<(String, qobuz::StartTrack)> {
    let mut queues = QUEUES.lock().ok()?;
    let queue = queues.get_mut(&player_id)?;
    let index = queue
        .rows
        .iter()
        .position(|row| row.unique_id == unique_id)?;
    // A track the list holds twice: the next poll must find the tapped row, not the playing one.
    queue.current = Some(index);
    let row = &queue.rows[index];
    Some((
        qobuz::loxone_id(&queue.list_path),
        qobuz::StartTrack {
            track: row.track.clone(),
            position: row.position,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEF_LIST: &str = "airable:https://1000000000.airable.io/id/qobuz/playlist/64085790";

    /// Two rows as an LS60 lists them (`getRows`, 2026-12-06), and a folder row.
    fn kef_rows() -> Vec<Value> {
        vec![
            json!({
                "title": "Sunrise (Live In NYC)",
                "type": "audio",
                "icon": "https://static.qobuz.com/images/covers/88/00/0060255780088_600.jpg",
                "path": "airable:https://1000000000.airable.io/id/qobuz/track/44396835",
                "mediaData": {
                    "metaData": {"artist": "Norah Jones", "album": "Day Breaks"},
                    "resources": [{"duration": 220000}]
                }
            }),
            json!({"title": "More", "type": "container", "path": "airable:https://x.airable.io/qobuz/more"}),
            json!({
                "title": "Abandoned Masquerade",
                "type": "audio",
                "path": "airable:https://1000000000.airable.io/id/qobuz/track/54319187",
                "mediaData": {"metaData": {"artist": "Hania Rani"}}
            }),
        ]
    }

    fn proxied(url: &str) -> String {
        format!("http://as/proxy?{url}")
    }

    #[test]
    fn a_list_becomes_the_queue_with_the_app_s_row_fields() {
        assert_eq!(set_list(9101, KEF_LIST, &kef_rows(), &proxied), 2);
        let (items, total, shuffle) = page(9101, 0, 50);
        assert_eq!((total, shuffle), (2, false));
        let first = &items[0];
        assert_eq!(first["qindex"], 0);
        assert_eq!(first["audiopath"], "spotify:track:44396835");
        assert_eq!(first["audiotype"], 5);
        assert_eq!(first["user"], "qobuz");
        assert_eq!(first["title"], "Sunrise (Live In NYC)");
        assert_eq!(first["artist"], "Norah Jones");
        assert_eq!(first["album"], "Day Breaks");
        assert_eq!(first["duration"], 220);
        assert_eq!(
            first["coverurl"],
            "http://as/proxy?https://static.qobuz.com/images/covers/88/00/0060255780088_600.jpg"
        );
        assert_eq!(first["station"], "");
        let id = first["unique_id"].as_str().unwrap();
        assert_eq!(id.len(), 12);
        assert!(id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // The second track keeps its place in the speaker's list for playing it.
        assert_eq!(items[1]["qindex"], 1);
        assert_eq!(items[1]["duration"], 0);
        assert_eq!(items[1]["coverurl"], "");

        // Paging, and the same ids when the list is read again.
        let (second_page, total, _) = page(9101, 1, 50);
        assert_eq!((second_page.len(), total), (1, 2));
        set_list(9101, KEF_LIST, &kef_rows(), &proxied);
        assert_eq!(page(9101, 0, 1).0[0]["unique_id"], first["unique_id"]);

        assert_eq!(set_list(9101, "", &[], &proxied), 0);
        assert_eq!(page(9101, 0, 50), (Vec::new(), 0, false));
    }

    #[test]
    fn the_playing_track_marks_its_row() {
        set_list(9102, KEF_LIST, &kef_rows(), &proxied);
        let (items, ..) = page(9102, 0, 50);
        let playing = "airable:https://1000000000.airable.io/id/qobuz/track/54319187";
        assert_eq!(
            observe(9102, KEF_LIST, playing, true),
            Some((1, items[1]["unique_id"].as_str().unwrap().to_string()))
        );
        assert!(page(9102, 0, 50).2, "shuffle is reported");
        // Another list, a track not in it, or no queue: nothing marked.
        assert_eq!(observe(9102, "qobuz:/album?id=1", playing, false), None);
        let other = "airable:https://1000000000.airable.io/id/qobuz/track/1";
        assert_eq!(observe(9102, KEF_LIST, other, false), None);
        assert_eq!(observe(9199, KEF_LIST, playing, false), None);
    }

    #[test]
    fn a_track_twice_in_the_list_keeps_the_row_that_plays() {
        let row = |id: &str| json!({"type": "audio", "title": id, "path": format!("qobuz:/track?id={id}")});
        let rows = [row("1"), row("2"), row("1")];
        let list = "qobuz:/playlist?id=7";
        set_list(9103, list, &rows, &proxied);
        assert_eq!(
            observe(9103, list, "qobuz:/track?id=1", false).unwrap().0,
            0
        );
        assert_eq!(
            observe(9103, list, "qobuz:/track?id=2", false).unwrap().0,
            1
        );
        assert_eq!(
            observe(9103, list, "qobuz:/track?id=1", false).unwrap().0,
            2
        );
        // Tapping the first copy while the second plays marks the tapped row.
        let (items, ..) = page(9103, 0, 50);
        play_target(9103, items[0]["unique_id"].as_str().unwrap()).unwrap();
        assert_eq!(
            observe(9103, list, "qobuz:/track?id=1", false).unwrap().0,
            0
        );
    }

    #[test]
    fn a_tapped_row_plays_the_list_from_that_track() {
        set_list(9104, KEF_LIST, &kef_rows(), &proxied);
        let (items, ..) = page(9104, 0, 50);
        let id = items[1]["unique_id"].as_str().unwrap();
        assert_eq!(
            play_target(9104, id),
            Some((
                "qobuz:playlist:64085790".to_string(),
                qobuz::StartTrack {
                    track: "qobuz:track:54319187".into(),
                    position: 2,
                }
            ))
        );
        assert_eq!(play_target(9104, "000000000000"), None);
        assert_eq!(play_target(9198, id), None);
    }
}
