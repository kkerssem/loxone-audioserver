//! Pure readers of the StreamUnlimited API's JSON: status, power, play mode, station and the
//! decisions made from them (fixture-tested in `tests.rs`).

use super::*;

/// Live radio has no pause: Loxone's pause stops it and the player then reads as empty, which
/// the Loxone App shows as "No music selected". While play can restart the station, show it
/// as paused instead, at the speaker's current volume.
pub(super) fn stopped_station_as_paused(
    status: &SpeakerStatus,
    last: Option<&SpeakerStatus>,
    can_restart: bool,
) -> Option<SpeakerStatus> {
    // A KEF on another input (TV, optical, …) reads that input as its source: not the radio.
    let stopped_empty = status.mode.is_none() && status.title.is_empty() && status.source == "wifi";
    if !(stopped_empty && can_restart) {
        return None;
    }
    let last = last?;
    Some(SpeakerStatus {
        power: status.power,
        mode: Some(Mode::Pause),
        volume: status.volume,
        muted: status.muted,
        position_s: 0,
        play_session: status.play_session.clone(),
        ..last.clone()
    })
}

/// A Qobuz item described the Naim way (`qobuz:/album?id=…`), which a KEF plays under airable.
pub(super) fn is_naim_qobuz(media: &Value) -> bool {
    media
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| path.starts_with("qobuz:/"))
}

/// A `getRows` reply as a page of rows. Errors come back as `{"error":{"message":…}}`.
pub(super) fn parse_rows(path: &str, body: Value) -> Result<ServiceRows> {
    if let Some(err) = body.get("error") {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("getRows {path}: {message}");
    }
    let rows = body
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = body
        .get("rowsCount")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(rows.len());
    Ok(ServiceRows { total, rows })
}

/// Player state after sending `action` towards `want_playing`.
pub(super) fn state_after(action: &str, want_playing: bool) -> &'static str {
    match (action, want_playing) {
        ("stop", _) => "stopped",
        (_, true) => "playing",
        (_, false) => "paused",
    }
}

/// The toggle sent less than [`TOGGLE_SETTLE`] ago, if any.
pub(super) fn assumed_state(pending: Option<Pending>, now: Instant) -> Option<Pending> {
    pending.filter(|p| now.saturating_duration_since(p.sent) < TOGGLE_SETTLE)
}

/// Naim `/nowplaying` remembers something to restart. Seen as `"1"` on a Mu-so Qb 2;
/// `1` and `true` are accepted too.
pub(super) fn naim_can_resume(now_playing: &Value) -> bool {
    match now_playing.get("canResume") {
        Some(Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        Some(Value::Bool(b)) => *b,
        _ => false,
    }
}

pub(super) fn player_view(player_data: &Value) -> PlayerView {
    PlayerView {
        state: player_data
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        nothing_to_resume: nothing_to_resume(player_data),
        can_pause: can_pause(player_data),
        replay_media: replay_media(player_data),
        play_session: play_session(player_data),
    }
}

/// `mediaRoles` of a live stream, if it carries the `path` the speaker needs to play it again.
pub(super) fn replay_media(player_data: &Value) -> Option<Value> {
    let media = player_data.get("mediaRoles")?;
    let has_path = media
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|p| !p.is_empty());
    // A Cast stream also has a `path`, but only its Cast sender can start it again: replaying
    // it here is accepted and plays nothing, and `play` fails afterwards (LS60, 2026-11-15).
    let from_cast = media
        .pointer("/mediaData/metaData/serviceID")
        .and_then(Value::as_str)
        == Some("googlecast");
    (is_live(player_data) && has_path && !from_cast).then(|| media.clone())
}

/// Live radio (vTuner, airable) lists no `pause` control and ignores the toggle. Other
/// players are paused even if `controls` is missing.
pub(super) fn can_pause(player_data: &Value) -> bool {
    !is_live(player_data)
        || player_data
            .pointer("/controls/pause")
            .and_then(Value::as_bool)
            == Some(true)
}

/// A stopped player with no track: after standby the speaker's queue is empty and `play` fails.
pub(super) fn nothing_to_resume(player_data: &Value) -> bool {
    player_data.get("state").and_then(Value::as_str) == Some("stopped")
        && json_str(player_data, "/trackRoles/title").is_empty()
}

/// A KEF physical source that is a real input (not a power state).
pub(super) fn is_kef_input(source: &str) -> bool {
    !matches!(source, "standby" | "powerOn")
}

pub(super) fn is_settled_state(state: &str) -> bool {
    matches!(state, "playing" | "paused" | "stopped" | "")
}

/// Control action that moves the player from `state` to playing / paused.
///
/// On this API `pause` is a **toggle** and `play` does not resume a paused stream (checked on a
/// Mu-so Qb 2 with Qobuz Connect, 2026-11-14). So: resume = `pause` while paused, start = `play`
/// while stopped, and nothing when already in the wanted state — sending `pause` to a paused
/// speaker would resume it. For a state still unknown after re-reading (transitional), a
/// pause does nothing rather than risk toggling the wrong way.
///
/// Live radio cannot be paused (`can_pause` false): it is stopped, and `play` restarts it.
pub fn control_for(state: &str, want_playing: bool, can_pause: bool) -> Option<&'static str> {
    match (state, want_playing) {
        ("playing", false) if !can_pause => Some("stop"),
        ("paused", true) | ("playing", false) => Some("pause"),
        (_, true) if state != "playing" => Some("play"),
        _ => None,
    }
}

/// `getData` answers a one-element array with the value, or `{ "error": … }`.
pub(super) fn unwrap_get_data(path: &str, body: Value) -> Result<Value> {
    if let Some(err) = body.get("error") {
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        bail!("getData {path}: {message}");
    }
    match body {
        Value::Array(mut items) if !items.is_empty() => Ok(items.swap_remove(0)),
        other => bail!("getData {path}: unexpected reply {other}"),
    }
}

pub(super) fn typed<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    value.get(key)
}

pub(super) fn kef_physical_source(value: &Value) -> Option<&str> {
    typed(value, "kefPhysicalSource").and_then(Value::as_str)
}

/// KEF power from the physical source: `standby` (auto-standby) and `powerOn` (standby from
/// the KEF app, no input selected) are both standby.
pub fn kef_power(source: &Value) -> SpeakerPower {
    match kef_physical_source(source) {
        Some(s) if !is_kef_input(s) => SpeakerPower::Standby,
        _ => SpeakerPower::On,
    }
}

/// Naim `/power` → `system` is `on`, or `lona` / `standby` when asleep.
pub fn naim_power(power: &Value) -> SpeakerPower {
    match power.get("system").and_then(Value::as_str) {
        Some("on") => SpeakerPower::On,
        Some(_) => SpeakerPower::Standby,
        None => SpeakerPower::On,
    }
}

/// A failed request, saying so when it timed out (reqwest's own message only names the URL).
pub(super) fn request_error(what: &str, e: reqwest::Error) -> anyhow::Error {
    if e.is_timeout() {
        anyhow::anyhow!("{what}: timed out")
    } else if e.is_connect() {
        anyhow::anyhow!("{what}: cannot connect")
    } else {
        anyhow::Error::new(e).context(what.to_string())
    }
}

/// Map a KEF physical input to the vendor-neutral source ids used by [`super::map`].
pub(super) fn normalize_kef_source(source: &str) -> &str {
    match source {
        "optic" => "optical",
        "analog" => "analog",
        other => other,
    }
}

/// Streaming service behind the current track (`mediaRoles…serviceID`), if any.
pub(super) fn service_id(player_data: &Value) -> Option<&str> {
    player_data
        .pointer("/mediaRoles/mediaData/metaData/serviceID")
        .and_then(Value::as_str)
}

pub(super) fn source_for(physical: Option<&str>, player_data: &Value) -> String {
    // `powerOn` is reported briefly while a KEF wakes up; it is not an input.
    if let Some(input) = physical.filter(|s| !matches!(*s, "wifi" | "standby" | "powerOn")) {
        return normalize_kef_source(input).to_string();
    }
    match service_id(player_data)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("airplay") => "airplay".to_string(),
        Some("spotify") => "spotify".to_string(),
        Some("googlecast") => "cast".to_string(),
        // Built-in internet radio: KEF uses airable, Naim uses vTuner.
        Some("airableradios" | "vtuner" | "tunein") => "radio".to_string(),
        Some(other) if !other.is_empty() => other.to_string(),
        _ => "wifi".to_string(),
    }
}

/// The Qobuz album or playlist a track plays from: `mediaRoles.path` names it while the
/// speaker plays a list the audioserver started (LS60 and Mu-so, 2026-12-06).
fn list_path(player_data: &Value) -> String {
    let media = json_str(player_data, "/mediaRoles/path");
    let track = json_str(player_data, "/trackRoles/path");
    if media != track && crate::qobuz::is_list(media) {
        media.to_string()
    } else {
        String::new()
    }
}

/// Build a [`SpeakerStatus`] from the raw `getData` values (pure, fixture-tested).
pub fn parse_status(
    power: SpeakerPower,
    player_data: &Value,
    volume: &Value,
    mute: Option<&Value>,
    play_time_ms: Option<&Value>,
    physical_source: Option<&str>,
) -> SpeakerStatus {
    let mode = match player_data.get("state").and_then(Value::as_str) {
        Some("playing") => Some(Mode::Play),
        Some("paused") => Some(Mode::Pause),
        _ => None,
    };
    let cover_url = cover_url(player_data);
    let duration_ms = player_data
        .pointer("/status/duration")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let position_ms = play_time_ms
        .and_then(|v| v.get("i64_"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    SpeakerStatus {
        power,
        mode,
        volume: volume
            .get("i32_")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, 100) as u8,
        muted: mute
            .and_then(|m| m.get("bool_"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        source: source_for(physical_source, player_data),
        title: json_str(player_data, "/trackRoles/title").to_string(),
        artist: json_str(player_data, "/trackRoles/mediaData/metaData/artist").to_string(),
        album: json_str(player_data, "/trackRoles/mediaData/metaData/album").to_string(),
        cover_url,
        duration_s: (duration_ms / 1000) as u32,
        position_s: position_ms / 1000,
        live: is_live(player_data),
        station_name: station_name(player_data),
        play_session: play_session(player_data),
        station: station(player_data),
        track_path: json_str(player_data, "/trackRoles/path").to_string(),
        list_path: list_path(player_data),
        play_mode: None,
        quality: crate::speaker::StreamQuality::from_player_data(player_data),
    }
}

/// The `playerPlayMode` names and what they mean.
pub(super) const PLAY_MODES: [(&str, bool, RepeatMode); 6] = [
    ("normal", false, RepeatMode::Off),
    ("repeatAll", false, RepeatMode::All),
    ("repeatOne", false, RepeatMode::One),
    ("shuffle", true, RepeatMode::Off),
    ("shuffleRepeatAll", true, RepeatMode::All),
    ("shuffleRepeatOne", true, RepeatMode::One),
];

/// Repeat and shuffle from `settings:/mediaPlayer/playMode`
/// (`{"type":"playerPlayMode","playerPlayMode":"repeatAll"}`).
pub fn parse_play_mode(value: &Value) -> Option<PlayMode> {
    let name = value.get("playerPlayMode")?.as_str()?;
    PLAY_MODES
        .iter()
        .find(|(n, ..)| *n == name)
        .map(|&(_, shuffle, repeat)| PlayMode { repeat, shuffle })
}

/// The `settings:/mediaPlayer/playMode` value for `mode`.
pub(super) fn play_mode_value(mode: PlayMode) -> Value {
    let name = PLAY_MODES
        .iter()
        .find(|&&(_, shuffle, repeat)| shuffle == mode.shuffle && repeat == mode.repeat)
        .map_or("normal", |(n, ..)| n);
    json!({ "type": "playerPlayMode", "playerPlayMode": name })
}

/// A live stream from the speaker's own app that its `mediaRoles` can start again (see
/// [`replay_media`]), keyed by its `path` so the same station keeps the same audiopath.
pub(super) fn station(player_data: &Value) -> Option<std::sync::Arc<SpeakerStation>> {
    let media = replay_media(player_data)?;
    let path = media.get("path").and_then(Value::as_str)?;
    Some(std::sync::Arc::new(SpeakerStation {
        audiopath: format!(
            "{STATION_AUDIOPATH_PREFIX}{}",
            crate::config::crc32_hex(path.as_bytes())
        ),
        media,
    }))
}

/// The base of a KEF's airable paths (`airable:https://<n>.airable.io`), from the path of its
/// Qobuz or Radio service in the `airable:` folder.
pub(super) fn airable_service_base(path: &str) -> Option<String> {
    crate::qobuz::airable_base(path).or_else(|| {
        let base = path
            .strip_prefix("airable:")?
            .strip_suffix("/airable/radios")?;
        base.starts_with("https://")
            .then(|| format!("airable:{base}"))
    })
}

/// The airable path of radio station `id` under a KEF's airable `base` ([`airable_service_base`]).
pub(super) fn airable_radio_path(base: &str, id: &str) -> String {
    format!("{base}/id/airable/radio/{id}")
}

/// The KEF's airable radio search for `query`: `?` and `=` escaped and the query quoted, as
/// its search form submits it (the Qobuz search has the same shape).
pub(super) fn airable_radio_search_path(base: &str, query: &str) -> String {
    format!(
        r"{base}/airable/radios/search\?q\=%22{}%22",
        urlencoding::encode(query)
    )
}

/// The stations among airable radio search rows (not its filter folders), at most `count`.
pub(super) fn radio_hits(rows: &[Value], count: usize) -> Vec<crate::speaker::RadioHit> {
    rows.iter()
        .filter_map(|row| {
            let id = crate::speaker::airable_radio_id(row)?;
            Some(crate::speaker::RadioHit {
                id: id.to_string(),
                name: json_str(row, "/title").to_string(),
                icon: row
                    .get("icon")
                    .and_then(Value::as_str)
                    .filter(|icon| !icon.is_empty())
                    .map(String::from),
            })
        })
        .take(count)
        .collect()
}

/// Name of the live station that plays (`mediaRoles.title`); the track title of a radio stream
/// is often the song (`"The The - Cognitive Dissident"`, airable on an LS60, 2026-11-19).
pub(super) fn station_name(player_data: &Value) -> String {
    if is_live(player_data) {
        json_str(player_data, "/mediaRoles/title").to_string()
    } else {
        String::new()
    }
}

/// Track icon, if it is an http(s) URL.
pub(super) fn cover_url(player_data: &Value) -> String {
    let cover = json_str(player_data, "/trackRoles/icon");
    if cover.starts_with("http://") || cover.starts_with("https://") {
        cover.to_string()
    } else {
        String::new()
    }
}

/// Play session id (`playId.timestamp`): constant while one stream plays, new on restart.
pub(super) fn play_session(player_data: &Value) -> String {
    player_data
        .pointer("/playId/timestamp")
        .and_then(Value::as_u64)
        .map(|t| t.to_string())
        .unwrap_or_default()
}

pub(super) fn is_live(player_data: &Value) -> bool {
    [
        "/trackRoles/mediaData/metaData/live",
        "/mediaRoles/mediaData/metaData/live",
    ]
    .iter()
    .any(|p| player_data.pointer(p).and_then(Value::as_bool) == Some(true))
}
