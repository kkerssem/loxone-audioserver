use super::*;

fn fixture(name: &str) -> Value {
    let text = match name {
        "ls60_radio" => {
            include_str!("../../../tests/fixtures/speakers/ls60_player_data_cast_radio_paused.json")
        }
        "muso_radio" => {
            include_str!("../../../tests/fixtures/speakers/muso_player_data_cast_radio_paused.json")
        }
        "muso_power" => include_str!("../../../tests/fixtures/speakers/muso_15081_power_on.json"),
        "ls60_airable" => include_str!(
            "../../../tests/fixtures/speakers/ls60_player_data_airable_radio_playing.json"
        ),
        "muso_vtuner" => include_str!(
            "../../../tests/fixtures/speakers/muso_player_data_vtuner_radio_playing.json"
        ),
        "ls60_qobuz" => include_str!(
            "../../../tests/fixtures/speakers/ls60_player_data_qobuz_connect_playing.json"
        ),
        "muso_qobuz" => include_str!(
            "../../../tests/fixtures/speakers/muso_player_data_qobuz_connect_playing.json"
        ),
        "ls60_qobuz_list" => include_str!(
            "../../../tests/fixtures/speakers/ls60_player_data_qobuz_playlist_playing.json"
        ),
        "muso_qobuz_list" => include_str!(
            "../../../tests/fixtures/speakers/muso_player_data_qobuz_playlist_playing.json"
        ),
        "muso_upnp" => {
            include_str!("../../../tests/fixtures/speakers/muso_player_data_upnp_playing.json")
        }
        "ls60_upnp" => {
            include_str!("../../../tests/fixtures/speakers/ls60_player_data_upnp_playing.json")
        }
        other => panic!("unknown fixture {other}"),
    };
    serde_json::from_str(text).unwrap()
}

fn first(v: Value) -> Value {
    unwrap_get_data("test", v).unwrap()
}

/// While the speaker's renderer plays our stream, both report it as `UPnP` with the DIDL
/// title we sent, which is how [`UpnpRadio::present`] recognises it (2026-12-05).
#[test]
fn a_stream_on_the_renderer_reads_as_upnp_with_our_title() {
    for name in ["muso_upnp", "ls60_upnp"] {
        let status = parse_status(
            SpeakerPower::On,
            // Captured as one `getData` value, not wrapped in a list.
            &fixture(name)["value"],
            &json!({"type":"i32_","i32_":20}),
            None,
            None,
            Some("wifi"),
        );
        assert_eq!(status.source, "upnp", "{name}");
        assert_eq!(status.title, "Phase0 Test Station", "{name}");
        assert_eq!(status.mode, Some(Mode::Play), "{name}");
        assert!(
            status.station.is_none(),
            "{name}: not the speaker's own station"
        );
    }
}

#[test]
fn ls60_cast_radio_paused() {
    let status = parse_status(
        SpeakerPower::On,
        &first(fixture("ls60_radio")),
        &json!({"type":"i32_","i32_":31}),
        Some(&json!({"bool_":false,"type":"bool_"})),
        Some(&json!({"type":"i64_","i64_":104148})),
        Some("wifi"),
    );
    assert_eq!(status.mode, Some(Mode::Pause));
    assert_eq!(status.title, "NPO Radio 2");
    assert_eq!(status.volume, 31);
    assert!(!status.muted);
    assert_eq!(status.source, "cast");
    assert!(status.live);
    assert_eq!(status.position_s, 104);
    assert_eq!(status.duration_s, 0);
    assert!(status.cover_url.is_empty(), "skin: icons are not URLs");
}

#[test]
fn muso_cast_radio_paused() {
    let status = parse_status(
        naim_power(&fixture("muso_power")),
        &first(fixture("muso_radio")),
        &json!({"type":"i32_","i32_":23}),
        None,
        None,
        None,
    );
    assert_eq!(status.power, SpeakerPower::On);
    assert_eq!(status.mode, Some(Mode::Pause));
    assert_eq!(status.title, "538 Non-Stop");
    assert_eq!(status.volume, 23);
    assert_eq!(status.source, "cast");
}

#[test]
fn native_app_radio_on_both_speakers() {
    let ls60 = parse_status(
        SpeakerPower::On,
        &first(fixture("ls60_airable")),
        &json!({"i32_": 31}),
        None,
        Some(&json!({"i64_": 78000})),
        Some("wifi"),
    );
    assert_eq!(ls60.mode, Some(Mode::Play));
    assert_eq!(ls60.title, "Radio Paradise Main Mix");
    assert_eq!(ls60.source, "radio");
    assert!(ls60.live);
    assert_eq!(ls60.cover_url, "http://static.airable.io/45/99/143921.png");
    assert_eq!(ls60.duration_s, 0);

    let muso = parse_status(
        SpeakerPower::On,
        &first(fixture("muso_vtuner")),
        &json!({"i32_": 23}),
        None,
        None,
        None,
    );
    assert_eq!(muso.mode, Some(Mode::Play));
    assert_eq!(muso.title, "Radio Paradise - Main Mix");
    assert_eq!(muso.source, "radio");
    assert!(muso.live);
    assert_eq!(
        muso.cover_url,
        "https://media.focal-naim.com/app/images/stations/2822.png"
    );
    assert_eq!(muso.duration_s, 0, "duration -1 means unknown");
}

#[test]
fn live_radio_keeps_the_station_name_apart_from_the_song() {
    let read = |data: &Value| {
        parse_status(
            SpeakerPower::On,
            data,
            &json!({"i32_": 40}),
            None,
            None,
            Some("wifi"),
        )
    };
    let mut song = first(fixture("ls60_airable"));
    song["trackRoles"]["title"] = json!("The The - Cognitive Dissident");
    let status = read(&song);
    assert_eq!(status.title, "The The - Cognitive Dissident");
    assert_eq!(status.station_name, "Radio Paradise Main Mix");

    let mut track = song.clone();
    track["trackRoles"]["mediaData"]["metaData"]["live"] = json!(false);
    track["mediaRoles"]["mediaData"]["metaData"]["live"] = json!(false);
    assert!(read(&track).station_name.is_empty(), "not radio");
}

#[test]
fn native_app_radio_is_a_replayable_station() {
    let status = |data: &Value| {
        parse_status(
            SpeakerPower::On,
            data,
            &json!({"i32_": 23}),
            None,
            None,
            None,
        )
    };
    // The capture has its stream path stripped; put a short one back.
    let mut vtuner = first(fixture("muso_vtuner"));
    vtuner["mediaRoles"]["path"] = json!("vtuner:c3RhdGlvbg==");
    let station = status(&vtuner).station.expect("vtuner station");
    assert!(station.audiopath.starts_with(STATION_AUDIOPATH_PREFIX));
    assert_eq!(station.media, vtuner["mediaRoles"]);
    assert_eq!(
        status(&vtuner).station.unwrap().audiopath,
        station.audiopath,
        "same station, same audiopath"
    );
    let mut other = vtuner.clone();
    other["mediaRoles"]["path"] = json!("vtuner:b3RoZXI=");
    assert_ne!(status(&other).station.unwrap().audiopath, station.audiopath);

    assert!(
        status(&first(fixture("muso_vtuner"))).station.is_none(),
        "no path"
    );
    assert!(
        status(&first(fixture("muso_radio"))).station.is_none(),
        "cast radio"
    );
    assert!(
        status(&first(fixture("muso_qobuz"))).station.is_none(),
        "qobuz connect"
    );
    assert!(
        status(&first(fixture("ls60_qobuz"))).station.is_none(),
        "qobuz connect"
    );
}

/// A playlist the audioserver started: `mediaRoles.path` names it, and it is the zone's list
/// (LS60 and Mu-so, 2026-12-06). Qobuz Connect and radio play from no list.
#[test]
fn a_qobuz_playlist_is_the_list_the_track_plays_from() {
    let read = |name| {
        parse_status(
            SpeakerPower::On,
            &first(fixture(name)),
            &json!({"i32_": 30}),
            None,
            None,
            None,
        )
    };
    let ls60 = read("ls60_qobuz_list");
    assert_eq!(
        ls60.list_path,
        "airable:https://1000000000.airable.io/id/qobuz/playlist/64085790"
    );
    assert_eq!(
        crate::qobuz::track_audiopath(&ls60.track_path).as_deref(),
        Some("qobuz:track:44396835")
    );
    let muso = read("muso_qobuz_list");
    assert_eq!(muso.list_path, "qobuz:/playlist?id=64085790");
    assert_eq!(muso.track_path, "qobuz:/track?id=44396835");
    for name in ["ls60_qobuz", "muso_qobuz", "ls60_airable", "muso_vtuner"] {
        assert_eq!(read(name).list_path, "", "{name}");
    }
}

#[test]
fn qobuz_connect_track_on_both_speakers() {
    for name in ["ls60_qobuz", "muso_qobuz"] {
        let status = parse_status(
            SpeakerPower::On,
            &first(fixture(name)),
            &json!({"i32_": 30}),
            None,
            Some(&json!({"i64_": 12000})),
            None,
        );
        assert_eq!(status.mode, Some(Mode::Play), "{name}");
        assert_eq!(status.title, "The Black Crow", "{name}");
        assert_eq!(status.artist, "Songs: Ohia", "{name}");
        assert_eq!(status.album, "The Lioness", "{name}");
        assert_eq!(status.duration_s, 436, "{name}");
        assert_eq!(status.position_s, 12, "{name}");
        assert_eq!(
            status.cover_url, "https://static.qobuz.com/images/covers/61/30/0656605003061_600.jpg",
            "{name}"
        );
        assert!(!status.play_session.is_empty(), "{name}");
        assert_eq!(status.source, "qobuzconnect", "{name}");
        assert!(!status.live, "{name}: a track is not a live stream");
    }
}

#[test]
fn music_track_metadata_and_cover() {
    let data = json!({
        "state": "playing",
        "status": {"duration": 431000},
        "trackRoles": {
            "title": "Hey Jude",
            "icon": "https://static.qobuz.com/images/covers/x.jpg",
            "mediaData": {"metaData": {"artist": "The Beatles", "album": "1"}}
        },
        "mediaRoles": {"mediaData": {"metaData": {"serviceID": "qobuz"}}}
    });
    let status = parse_status(
        SpeakerPower::On,
        &data,
        &json!({"i32_": 140}),
        Some(&json!({"bool_": true})),
        Some(&json!({"i64_": 61500})),
        Some("wifi"),
    );
    assert_eq!(status.mode, Some(Mode::Play));
    assert_eq!(status.artist, "The Beatles");
    assert_eq!(status.album, "1");
    assert_eq!(
        status.cover_url,
        "https://static.qobuz.com/images/covers/x.jpg"
    );
    assert_eq!(status.duration_s, 431);
    assert_eq!(status.position_s, 61);
    assert_eq!(status.volume, 100, "clamped");
    assert!(status.muted);
    assert_eq!(status.source, "qobuz");
}

#[test]
fn physical_inputs_and_services_map_to_sources() {
    let empty = json!({});
    assert_eq!(source_for(Some("optic"), &empty), "optical");
    assert_eq!(source_for(Some("bluetooth"), &empty), "bluetooth");
    assert_eq!(source_for(Some("wifi"), &empty), "wifi");
    assert_eq!(
        source_for(Some("powerOn"), &empty),
        "wifi",
        "transient wake value is not an input"
    );
    assert_eq!(source_for(None, &empty), "wifi");
    let airplay = json!({"mediaRoles": {"mediaData": {"metaData": {"serviceID": "airplay"}}}});
    assert_eq!(source_for(Some("wifi"), &airplay), "airplay");
    let spotify = json!({"mediaRoles": {"mediaData": {"metaData": {"serviceID": "spotify"}}}});
    assert_eq!(source_for(None, &spotify), "spotify");
}

#[test]
fn stopped_or_unknown_state_has_no_mode() {
    let status = parse_status(
        SpeakerPower::On,
        &json!({"state": "stopped", "trackRoles": {}}),
        &json!({"i32_": 10}),
        None,
        None,
        None,
    );
    assert_eq!(status.mode, None);
    assert!(status.title.is_empty());
}

#[test]
fn play_pause_use_the_toggle_only_when_needed() {
    assert_eq!(control_for("paused", true, true), Some("pause"));
    assert_eq!(control_for("playing", false, true), Some("pause"));
    assert_eq!(control_for("playing", true, true), None);
    assert_eq!(control_for("paused", false, true), None, "must not resume");
    assert_eq!(control_for("stopped", false, true), None);
    assert_eq!(control_for("stopped", true, true), Some("play"));
    assert_eq!(control_for("", true, true), Some("play"));
    assert_eq!(
        control_for("buffering", false, true),
        None,
        "unknown state: do not toggle"
    );
    assert_eq!(control_for("buffering", true, true), Some("play"));
}

#[test]
fn play_session_comes_from_play_id() {
    let track = |play: u64| json!({"playId": {"timestamp": play}});
    assert_eq!(play_session(&track(545638249)), "545638249");
    assert_ne!(play_session(&track(1)), play_session(&track(2)));
    assert_eq!(play_session(&json!({})), "");
    assert_eq!(
        cover_url(&json!({"trackRoles": {"icon": "skin:radio"}})),
        "",
        "not an http(s) URL"
    );
}

#[test]
fn live_radio_is_stopped_and_restarted() {
    assert_eq!(control_for("playing", false, false), Some("stop"));
    assert_eq!(control_for("stopped", false, false), None);
    assert_eq!(control_for("stopped", true, false), Some("play"));
    for yes in [json!("1"), json!(1), json!(true), json!("true")] {
        assert!(naim_can_resume(&json!({"canResume": yes})), "{yes}");
    }
    for no in [json!("0"), json!(0), json!(false), json!(null)] {
        assert!(!naim_can_resume(&json!({"canResume": no})), "{no}");
    }
    assert!(!naim_can_resume(&json!({})));
}

#[test]
fn only_live_streams_without_a_pause_control_cannot_pause() {
    assert!(!can_pause(&first(fixture("muso_vtuner"))));
    assert!(!can_pause(&first(fixture("ls60_airable"))));
    assert!(can_pause(&first(fixture("ls60_qobuz"))));
    assert!(can_pause(&first(fixture("muso_qobuz"))));
    assert!(
        can_pause(&json!({"state": "playing"})),
        "no controls listed"
    );
    assert!(can_pause(&json!({
        "trackRoles": {"mediaData": {"metaData": {"live": true}}},
        "controls": {"pause": true}
    })));
}

#[test]
fn empty_stopped_player_has_nothing_to_resume() {
    // Captured from an LS60 woken from app-standby.
    let after_standby = json!({
        "trackRoles": {}, "mediaRoles": {}, "state": "stopped",
        "error": "Directory is empty. No playable items found."
    });
    assert!(nothing_to_resume(&after_standby));
    assert!(!nothing_to_resume(&first(fixture("ls60_qobuz"))));
    assert!(!nothing_to_resume(
        &json!({"state": "stopped", "trackRoles": {"title": "Song"}})
    ));
}

#[test]
fn toggle_target_is_assumed_only_inside_the_settle_window() {
    let now = Instant::now();
    let pending = |state| Pending {
        state,
        can_pause: Some(true),
        sent: now,
    };
    assert!(assumed_state(None, now).is_none());
    assert_eq!(
        assumed_state(Some(pending("paused")), now).map(|p| p.state),
        Some("paused")
    );
    assert!(
        assumed_state(Some(pending("playing")), now + TOGGLE_SETTLE).is_none(),
        "expired"
    );
}

#[test]
fn power_parsing_per_vendor() {
    assert_eq!(
        kef_power(&json!({"kefPhysicalSource": "standby"})),
        SpeakerPower::Standby
    );
    assert_eq!(
        kef_power(&json!({"kefPhysicalSource": "wifi"})),
        SpeakerPower::On
    );
    // Standby set from the KEF app reads as source `powerOn` (LS60, 2026-11-14).
    assert_eq!(
        kef_power(&json!({"kefPhysicalSource": "powerOn"})),
        SpeakerPower::Standby
    );
    assert_eq!(naim_power(&json!({"system": "on"})), SpeakerPower::On);
    assert_eq!(
        naim_power(&json!({"system": "lona"})),
        SpeakerPower::Standby
    );
    assert_eq!(naim_power(&json!({})), SpeakerPower::On);
}

#[test]
fn get_data_unwraps_array_and_errors() {
    assert_eq!(
        unwrap_get_data("p", json!([{"i32_": 5}])).unwrap(),
        json!({"i32_": 5})
    );
    let err = unwrap_get_data(
        "p",
        json!({"error": {"message": "Node at path 'p' does not exist"}}),
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not exist"));
    assert!(unwrap_get_data("p", json!([])).is_err());
}

/// Local stand-in for the speaker HTTP API: serves fixtures and records write requests.
mod http {
    use super::*;
    use axum::{
        extract::{Query, State},
        routing::{get, post},
        Json, Router,
    };
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Fake {
        data: Arc<HashMap<String, Value>>,
        writes: Arc<Mutex<Vec<Value>>>,
        reads: Arc<Mutex<Vec<String>>>,
    }

    fn fake_with(entries: &[(&str, Value)]) -> Fake {
        Fake {
            data: Arc::new(
                entries
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn getdata_router(fake: &Fake) -> (Fake, Router<Fake>) {
        (
            fake.clone(),
            Router::new()
                .route("/api/getData", get(get_data))
                .route("/api/setData", post(set_data)),
        )
    }

    async fn get_data(
        State(fake): State<Fake>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        let path = q.get("path").cloned().unwrap_or_default();
        fake.reads.lock().unwrap().push(path.clone());
        Json(match fake.data.get(&path) {
            Some(v) => json!([v]),
            None => {
                json!({"error": {"message": format!("Node at path '{path}' does not exist")}})
            }
        })
    }

    async fn set_data(State(fake): State<Fake>, Json(body): Json<Value>) -> Json<Value> {
        fake.writes.lock().unwrap().push(body);
        Json(json!({}))
    }

    async fn naim_power_get() -> Json<Value> {
        Json(json!({"system": "lona"}))
    }

    async fn naim_power_put(
        State(fake): State<Fake>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        fake.writes
            .lock()
            .unwrap()
            .push(json!({"naim_power": q.get("system")}));
        Json(json!({}))
    }

    async fn serve(fake: Fake, router: Router<Fake>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = router.with_state(fake);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        addr.to_string()
    }

    /// A Naim whose port-80 and 15081 APIs are both the fake at `addr`.
    fn naim_on(addr: &str) -> Stream800 {
        let mut speaker = Stream800::new(addr, Vendor::Naim);
        speaker.naim_base = format!("http://{addr}");
        speaker.wake = QUICK_WAKE;
        speaker
    }

    fn kef_on(addr: &str) -> Stream800 {
        let mut speaker = Stream800::new(addr, Vendor::Kef);
        speaker.wake = QUICK_WAKE;
        speaker
    }

    const QUICK_WAKE: WakeTiming = WakeTiming {
        timeout: Duration::from_millis(400),
        retry: Duration::from_millis(10),
        play_check: Duration::from_millis(60),
    };

    fn plays(writes: &[Value]) -> usize {
        writes
            .iter()
            .filter(|w| w["value"]["control"] == "play")
            .count()
    }

    /// Naim `/power` that reads `lona` until a `PUT ?system=on` arrives.
    async fn naim_power_wakes(State(fake): State<Fake>) -> Json<Value> {
        let woken = fake
            .writes
            .lock()
            .unwrap()
            .contains(&json!({"naim_power": "on"}));
        Json(json!({"system": if woken { "on" } else { "lona" }}))
    }

    #[tokio::test]
    async fn a_station_wakes_a_sleeping_naim_before_it_plays() {
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            json!({"state": "playing"}),
        )]));
        let addr = serve(
            fake.clone(),
            router.route("/power", get(naim_power_wakes).put(naim_power_put)),
        )
        .await;
        let speaker = naim_on(&addr);
        let station = json!({"type": "audio", "path": "vtuner:x"});
        speaker.play_station(&station).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(writes[0], json!({"naim_power": "on"}));
        assert_eq!(
            writes[1]["value"],
            json!({"control": "play", "mediaRoles": station})
        );
        assert_eq!(writes.len(), 2, "played once: it plays straight away");
        assert!(kept(&speaker).is_some(), "pause stops it, play replays it");
    }

    #[tokio::test]
    async fn a_naim_whose_power_lookup_fails_is_woken_anyway() {
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            json!({"state": "playing"}),
        )]));
        let addr = serve(
            fake.clone(),
            router.route("/power", axum::routing::put(naim_power_put)),
        )
        .await;
        let speaker = naim_on(&addr);
        speaker
            .play_item(&json!({"path": "qobuz:/album?id=A1"}))
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(writes[0], json!({"naim_power": "on"}));
        assert_eq!(plays(&writes), 1);
    }

    #[tokio::test]
    async fn a_kef_on_another_input_switches_to_wifi_for_a_station() {
        let (fake, router) = getdata_router(&fake_with(&[
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "tv"}),
            ),
            (PATH_PLAYER_DATA, json!({"state": "playing"})),
        ]));
        let addr = serve(fake.clone(), router).await;
        let speaker = kef_on(&addr);
        let station = json!({"type": "audio", "path": "airable:x"});
        speaker.play_station(&station).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes[0],
            json!({"path": PATH_KEF_SOURCE, "role": "value",
                   "value": {"type": "kefPhysicalSource", "kefPhysicalSource": "wifi"}})
        );
        assert_eq!(plays(&writes), 1);
    }

    #[tokio::test]
    async fn a_play_dropped_by_a_waking_kef_is_sent_again() {
        // Woken from standby, the player stays stopped: the play was lost while it started.
        let (fake, router) = getdata_router(&fake_with(&[
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "standby"}),
            ),
            (PATH_PLAYER_DATA, json!({"state": "stopped"})),
        ]));
        let addr = serve(fake.clone(), router).await;
        let speaker = kef_on(&addr);
        speaker
            .play_station(&json!({"path": "airable:x"}))
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert!(plays(&writes) >= 2, "play sent again: {writes:?}");
    }

    #[tokio::test]
    async fn an_awake_kef_on_wifi_plays_at_once() {
        let (fake, router) = getdata_router(&fake_with(&[
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "wifi"}),
            ),
            (PATH_PLAYER_DATA, json!({"state": "stopped"})),
        ]));
        let addr = serve(fake.clone(), router).await;
        kef_on(&addr)
            .play_station(&json!({"path": "airable:x"}))
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes.len(),
            1,
            "no input switch, no second play: {writes:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_naim_power_lookup_keeps_the_last_power() {
        let (fake, router) = getdata_router(&Fake::default());
        let addr = serve(fake, router.route("/power", get(naim_power_get))).await;
        let mut speaker = naim_on(&addr);
        assert_eq!(speaker.status().await.unwrap().power, SpeakerPower::Standby);
        // The lookup now fails (port 15081 gone quiet): still standby, not "on".
        speaker.naim_base = "http://127.0.0.1:9".to_string();
        assert_eq!(speaker.status().await.unwrap().power, SpeakerPower::Standby);
    }

    async fn naim_now_playing(
        State(fake): State<Fake>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        if let Some(cmd) = q.get("cmd") {
            fake.writes.lock().unwrap().push(json!({"naim_cmd": cmd}));
            return Json(json!({}));
        }
        let can_resume = fake.data.get("naim:canResume").cloned();
        Json(json!({"canResume": can_resume.unwrap_or(json!("0"))}))
    }

    fn kef_fake() -> Fake {
        let mut data = HashMap::new();
        data.insert(PATH_PLAYER_DATA.to_string(), first(fixture("ls60_radio")));
        data.insert(PATH_VOLUME.to_string(), json!({"type":"i32_","i32_":31}));
        data.insert(PATH_MUTE.to_string(), json!({"type":"bool_","bool_":false}));
        data.insert(
            PATH_PLAY_TIME.to_string(),
            json!({"type":"i64_","i64_":104148}),
        );
        data.insert(
            PATH_KEF_SOURCE.to_string(),
            json!({"type":"kefPhysicalSource","kefPhysicalSource":"wifi"}),
        );
        Fake {
            data: Arc::new(data),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn kef_status_and_commands_over_http() {
        let fake = kef_fake();
        let router = Router::new()
            .route("/api/getData", get(get_data))
            .route("/api/setData", post(set_data));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);

        let status = speaker.status().await.unwrap();
        assert_eq!(status.title, "NPO Radio 2");
        assert_eq!(status.volume, 31);
        assert_eq!(status.source, "cast");
        assert_eq!(status.position_s, 104);

        // Fixture is paused: pause is a no-op, play resumes via the `pause` toggle.
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        speaker.set_volume(42).await.unwrap();
        speaker.power(false).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes,
            vec![
                json!({"path": "player:player/control", "role": "activate", "value": {"control": "pause"}}),
                json!({"path": "player:volume", "role": "value", "value": {"type": "i32_", "i32_": 42}}),
                json!({"path": "settings:/kef/play/physicalSource", "role": "value",
                       "value": {"type": "kefPhysicalSource", "kefPhysicalSource": "standby"}}),
            ]
        );
    }

    #[tokio::test]
    async fn naim_standby_short_circuits_status_and_power_uses_15081_api() {
        let fake = Fake::default();
        let router = Router::new()
            .route("/power", get(naim_power_get).put(naim_power_put))
            .route("/api/getData", get(get_data));
        let addr = serve(fake.clone(), router).await;
        // getData is never reached: a speaker in standby returns early.
        let speaker = naim_on(&addr);

        let status = speaker.status().await.unwrap();
        assert_eq!(status.power, SpeakerPower::Standby);
        speaker.power(true).await.unwrap();
        speaker.power(false).await.unwrap();
        assert_eq!(
            fake.writes.lock().unwrap().clone(),
            vec![json!({"naim_power": "on"}), json!({"naim_power": "lona"})]
        );
    }

    #[tokio::test]
    async fn double_pause_sends_one_toggle_and_play_toggles_back() {
        // The speaker keeps reporting "playing" (it applies the toggle late).
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            json!({"state": "playing"}),
        )]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);

        speaker.pause().await.unwrap();
        speaker.pause().await.unwrap();
        assert_eq!(
            fake.writes.lock().unwrap().len(),
            1,
            "second pause inside the settle window must not toggle back"
        );
        speaker.play().await.unwrap();
        let controls: Vec<Value> = fake
            .writes
            .lock()
            .unwrap()
            .iter()
            .map(|w| w["value"]["control"].clone())
            .collect();
        assert_eq!(controls, vec![json!("pause"), json!("pause")]);
    }

    #[tokio::test]
    async fn live_radio_pause_sends_stop() {
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            first(fixture("muso_vtuner")),
        )]));
        let host = serve(fake.clone(), router).await;
        Stream800::new(&host, Vendor::Naim).pause().await.unwrap();
        let controls: Vec<Value> = fake
            .writes
            .lock()
            .unwrap()
            .iter()
            .map(|w| w["value"]["control"].clone())
            .collect();
        assert_eq!(controls, vec![json!("stop")]);
    }

    /// Captured from a Mu-so Qb 2 right after `stop` on vTuner radio.
    fn stopped_radio() -> Value {
        json!({"state": "stopped", "error": "", "keepActive": false, "streamerError": {}})
    }

    #[tokio::test]
    async fn naim_restarts_stopped_radio_via_now_playing() {
        for (can_resume, expected) in [("1", vec![json!({"naim_cmd": "play"})]), ("0", vec![])] {
            let (fake, router) = getdata_router(&fake_with(&[
                (PATH_PLAYER_DATA, stopped_radio()),
                ("naim:canResume", json!(can_resume)),
            ]));
            let addr = serve(
                fake.clone(),
                router.route("/nowplaying", get(naim_now_playing)),
            )
            .await;
            naim_on(&addr).play().await.unwrap();
            assert_eq!(
                *fake.writes.lock().unwrap(),
                expected,
                "canResume {can_resume}"
            );
        }
    }

    /// `getRows`: the `rows:<path>` entry, paged by `from` / `to` (inclusive, like the
    /// speaker), or the speaker's error.
    async fn get_rows(
        State(fake): State<Fake>,
        Query(q): Query<HashMap<String, String>>,
    ) -> Json<Value> {
        let path = q.get("path").cloned().unwrap_or_default();
        let from: usize = q.get("from").and_then(|v| v.parse().ok()).unwrap_or(0);
        let to: usize = q.get("to").and_then(|v| v.parse().ok()).unwrap_or(0);
        Json(match fake.data.get(&format!("rows:{path}")) {
            Some(Value::Array(rows)) => json!({
                "rows": rows.iter().skip(from).take(to + 1 - from).collect::<Vec<_>>(),
                "rowsCount": rows.len(),
            }),
            _ => json!({"error": {"message": format!("Node at path '{path}' does not exist")}}),
        })
    }

    #[tokio::test]
    async fn qobuz_browse_play_and_skip_over_http() {
        let tracks: Vec<Value> = (1..=5)
            .map(|i| json!({"type": "audio", "path": format!("qobuz:/track?id={i}"), "title": format!("T{i}")}))
            .collect();
        let (fake, router) = getdata_router(&fake_with(&[(
            "rows:qobuz:/user/favourites/tracks",
            json!(tracks),
        )]));
        let addr = serve(
            fake.clone(),
            router
                .route("/api/getRows", get(get_rows))
                .route("/nowplaying", get(naim_now_playing))
                .route("/power", get(|| async { Json(json!({"system": "on"})) })),
        )
        .await;
        let speaker = naim_on(&addr);

        let page = speaker
            .browse("qobuz:/user/favourites/tracks", 1, 2)
            .await
            .unwrap();
        assert_eq!(page.total, 5);
        let titles: Vec<&str> = page
            .rows
            .iter()
            .map(|r| r["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["T2", "T3"]);
        let missing = speaker.browse("qobuz:/nope", 0, 5).await.unwrap_err();
        assert!(missing.to_string().contains("does not exist"));

        let album =
            json!({"type": "container", "path": "qobuz:/album?id=A1", "containerPlayable": true});
        speaker.play_item(&album).await.unwrap();
        speaker.skip(true).await.unwrap();
        speaker.skip(false).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes[0]["value"],
            json!({"control": "play", "mediaRoles": album})
        );
        assert_eq!(writes[1], json!({"naim_cmd": "next"}));
        assert_eq!(writes[2], json!({"naim_cmd": "prev"}));

        let kef = Stream800::new(&addr, Vendor::Kef);
        kef.skip(true).await.unwrap();
        kef.skip(false).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(writes[3]["path"], json!(PATH_PLAYER_CONTROL));
        assert_eq!(writes[3]["value"], json!({"control": "next"}));
        assert_eq!(writes[4]["value"], json!({"control": "previous"}));
    }

    #[tokio::test]
    async fn a_kef_plays_a_qobuz_item_under_its_airable_service() {
        let base = "https://1000000000.airable.io";
        let (fake, router) = getdata_router(&fake_with(&[
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "wifi"}),
            ),
            (PATH_PLAYER_DATA, json!({"state": "playing"})),
            (
                "rows:airable:",
                json!([
                    {"title": "Radio", "path": format!("airable:{base}/airable/radios")},
                    {"title": "Qobuz", "path": format!("airable:{base}/qobuz")},
                ]),
            ),
        ]));
        let addr = serve(fake.clone(), router.route("/api/getRows", get(get_rows))).await;
        let speaker = kef_on(&addr);

        let playlist = json!({"type": "container", "path": "qobuz:/playlist?id=64085840", "containerPlayable": true});
        speaker.play_item(&playlist).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes.last().unwrap()["value"]["mediaRoles"],
            json!({"type": "container", "containerPlayable": true,
                   "path": format!("airable:{base}/id/qobuz/playlist/64085840")})
        );
        assert_eq!(
            speaker.airable_base.lock().unwrap().as_deref(),
            Some(format!("airable:{base}").as_str())
        );
        // Anything else plays as it is.
        speaker
            .play_item(&json!({"path": "airable:x"}))
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes.last().unwrap()["value"]["mediaRoles"],
            json!({"path": "airable:x"})
        );
    }

    #[tokio::test]
    async fn a_kef_starts_a_playlist_at_the_tapped_track() {
        let base = "https://1000000000.airable.io";
        let list = format!("airable:{base}/id/qobuz/playlist/64085840");
        let tracks: Vec<Value> = (0..10)
            .map(|i| json!({"type": "audio", "path": format!("airable:{base}/id/qobuz/track/{}", 100 + i)}))
            .collect();
        let (fake, router) = getdata_router(&fake_with(&[
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "wifi"}),
            ),
            (PATH_PLAYER_DATA, json!({"state": "playing"})),
            (
                "rows:airable:",
                json!([{"title": "Qobuz", "path": format!("airable:{base}/qobuz")}]),
            ),
            (format!("rows:{list}").as_str(), json!(tracks)),
        ]));
        let addr = serve(fake.clone(), router.route("/api/getRows", get(get_rows))).await;
        let speaker = kef_on(&addr);
        let playlist = json!({"type": "container", "path": "qobuz:/playlist?id=64085840", "containerPlayable": true});
        let start = |track: u32, position| crate::qobuz::StartTrack {
            track: format!("qobuz:track:{track}"),
            position,
        };
        let last = || fake.writes.lock().unwrap().last().unwrap()["value"].clone();

        speaker
            .play_item_from(&playlist, &start(105, 5))
            .await
            .unwrap();
        assert_eq!(
            last(),
            json!({"control": "play", "type": "itemInContainer", "index": 5,
                   "mediaRoles": {"type": "container", "containerPlayable": true, "path": list}})
        );
        // A position one off (counted from 1) still finds the track.
        speaker
            .play_item_from(&playlist, &start(105, 6))
            .await
            .unwrap();
        assert_eq!(last()["index"], 5);
        // Not near its position: the list plays from the start.
        speaker
            .play_item_from(&playlist, &start(109, 1))
            .await
            .unwrap();
        assert_eq!(
            last(),
            json!({"control": "play",
                   "mediaRoles": {"type": "container", "containerPlayable": true, "path": list}})
        );
        // Anything but a Qobuz list plays as it is.
        let other = json!({"path": "airable:x"});
        speaker
            .play_item_from(&other, &start(105, 5))
            .await
            .unwrap();
        assert_eq!(last(), json!({"control": "play", "mediaRoles": other}));
    }

    #[tokio::test]
    async fn a_naim_starts_a_playlist_at_the_tapped_track() {
        let list = "qobuz:/playlist?id=73";
        let tracks: Vec<Value> = (0..12)
            .map(|i| json!({"type": "audio", "path": format!("qobuz:/track?id={}", 100 + i)}))
            .collect();
        let (fake, router) = getdata_router(&fake_with(&[(
            format!("rows:{list}").as_str(),
            json!(tracks),
        )]));
        let addr = serve(
            fake.clone(),
            router
                .route("/api/getRows", get(get_rows))
                .route("/power", get(|| async { Json(json!({"system": "on"})) })),
        )
        .await;
        let speaker = naim_on(&addr);
        let playlist = json!({"type": "container", "path": list, "containerPlayable": true});
        let start = crate::qobuz::StartTrack {
            track: "qobuz:track:110".into(),
            position: 10,
        };
        speaker.play_item_from(&playlist, &start).await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes.last().unwrap()["value"],
            json!({"control": "play", "type": "itemInContainer", "index": 10, "mediaRoles": playlist})
        );
    }

    #[tokio::test]
    async fn a_kef_browses_qobuz_under_its_airable_service() {
        let base = "airable:https://1000000000.airable.io";
        let albums = format!("{base}/qobuz/favorites/albums");
        let (fake, router) = getdata_router(&fake_with(&[
            (
                "rows:airable:",
                json!([{"title": "Qobuz", "path": format!("{base}/qobuz")}]),
            ),
            (
                format!("rows:{albums}").as_str(),
                json!([{"type": "container", "title": "Dummy",
                        "path": format!("{base}/id/qobuz/album/0004228285532")}]),
            ),
        ]));
        let addr = serve(fake, router.route("/api/getRows", get(get_rows))).await;
        let kef = kef_on(&addr);
        let page = kef
            .browse("qobuz:/user/favourites/albums", 0, 10)
            .await
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.rows[0]["title"], "Dummy");
        // Its own folders, from its rows, go as they are.
        assert_eq!(kef.browse(&albums, 0, 10).await.unwrap().total, 1);
        let err = kef.browse("qobuz:/featured/", 0, 10).await.unwrap_err();
        assert!(err.to_string().contains("no kef folder"), "{err}");
    }

    #[tokio::test]
    async fn a_kef_plays_a_beo_radio_favorite_as_its_airable_station() {
        let path = "airable:https://1.airable.io/id/airable/radio/1649039696902036";
        // What the speaker describes the station as (`roles=@all`, LS60, trimmed).
        let station = json!({
            "id": "airable://airable/radio/1649039696902036",
            "type": "container",
            "containerPlayable": true,
            "audioType": "audioBroadcast",
            "title": "NPO Radio 2",
            "context": {"path": "airable:context:x"},
            "mediaData": {"metaData": {"serviceID": "airableRadios", "live": true}},
        });
        let (fake, router) = getdata_router(&fake_with(&[
            (
                "rows:airable:",
                json!([{"title": "Radio", "path": "airable:https://1.airable.io/airable/radios"}]),
            ),
            (path, station.clone()),
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "wifi"}),
            ),
            (PATH_PLAYER_DATA, json!({"state": "stopped"})),
        ]));
        let addr = serve(fake.clone(), router.route("/api/getRows", get(get_rows))).await;
        let kef = kef_on(&addr);
        kef.play_station(&json!({"beoradio": {"stationId": "1649039696902036"}}))
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        let mut expected = station;
        expected["path"] = json!(path);
        assert_eq!(writes.last().unwrap()["value"]["mediaRoles"], expected);

        // A station from the airable search plays the same way.
        kef.play_station(&crate::speaker::airable_station_media("1649039696902036"))
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(writes.last().unwrap()["value"]["mediaRoles"], expected);

        // A station the speaker does not know is not played.
        let err = kef
            .play_station(&json!({"beoradio": {"stationId": "1"}}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        assert_eq!(fake.writes.lock().unwrap().len(), writes.len());
    }

    #[tokio::test]
    async fn a_kef_searches_airable_radio_and_skips_the_filter_folders() {
        let base = "airable:https://1.airable.io";
        let search = format!(r"{base}/airable/radios/search\?q\=%22npo%20radio%202%22");
        let station = |id: u64, title: &str| {
            json!({"type": "container", "title": title,
                   "icon": format!("http://static.airable.io/{id}.png"),
                   "path": format!("{base}/id/airable/radio/{id}")})
        };
        let (fake, router) = getdata_router(&fake_with(&[
            (
                "rows:airable:",
                json!([{"title": "Radio", "path": format!("{base}/airable/radios")}]),
            ),
            (
                format!("rows:{search}").as_str(),
                json!([
                    {"type": "container", "title": "By Location",
                     "path": format!(r"{base}/airable/radios/filter/origins\?q\=%22npo+radio+2%22")},
                    station(1649039696902036, "NPO Radio 2"),
                    station(1649039696902037, "NPO Radio 2 Soul & Jazz"),
                ]),
            ),
        ]));
        let addr = serve(fake, router.route("/api/getRows", get(get_rows))).await;
        let hits = kef_on(&addr).search_radio("npo radio 2", 1).await.unwrap();
        assert_eq!(
            hits,
            vec![crate::speaker::RadioHit {
                id: "1649039696902036".into(),
                name: "NPO Radio 2".into(),
                icon: Some("http://static.airable.io/1649039696902036.png".into()),
            }]
        );
        // A Naim has no airable radio.
        let err = naim_on(&addr).search_radio("npo", 5).await.unwrap_err();
        assert!(err.to_string().contains("only a kef"), "{err}");
    }

    #[tokio::test]
    async fn a_kef_without_qobuz_says_so() {
        let (fake, router) = getdata_router(&fake_with(&[(
            "rows:airable:",
            json!([{"title": "Podcasts", "path": "airable:https://1.airable.io/airable/feeds"}]),
        )]));
        let addr = serve(fake.clone(), router.route("/api/getRows", get(get_rows))).await;
        let err = kef_on(&addr)
            .play_item(&json!({"type": "container", "path": "qobuz:/album?id=A1"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no qobuz"), "{err}");
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    fn controls_sent(fake: &Fake) -> Vec<Value> {
        fake.writes
            .lock()
            .unwrap()
            .iter()
            .map(|w| {
                w.get("naim_cmd")
                    .map(|c| json!(format!("naim:{}", c.as_str().unwrap())))
                    .unwrap_or_else(|| w["value"]["control"].clone())
            })
            .collect()
    }

    /// A Naim that keeps reporting `player_data`, with `/nowplaying` able to resume.
    async fn naim_reporting(player_data: Value) -> (Fake, Stream800) {
        let (fake, router) = getdata_router(&fake_with(&[
            (PATH_PLAYER_DATA, player_data),
            ("naim:canResume", json!("1")),
        ]));
        let addr = serve(
            fake.clone(),
            router.route("/nowplaying", get(naim_now_playing)),
        )
        .await;
        (fake, naim_on(&addr))
    }

    /// A live stream with the replayable `mediaRoles.path` (fixtures have it stripped).
    fn with_replay_path(mut player_data: Value) -> Value {
        player_data["mediaRoles"]["path"] = json!("airable:https://example.airable.io/id/radio/1");
        player_data
    }

    #[tokio::test]
    async fn interrupted_live_radio_is_replayed_and_a_track_is_not() {
        let radio = with_replay_path(first(fixture("ls60_airable")));
        assert_eq!(radio["state"], json!("playing"), "fixture plays");
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, radio.clone())]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);

        assert!(speaker.interrupt().await.unwrap());
        assert!(speaker.resume_interrupted().await.unwrap());
        assert!(
            !speaker.resume_interrupted().await.unwrap(),
            "the kept stream is replayed once"
        );
        // A pause right after the replay stops the radio and keeps it, so play restarts it.
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            controls_sent(&fake),
            vec![json!("play"), json!("stop"), json!("play")]
        );
        assert_eq!(writes[0]["value"]["mediaRoles"], radio["mediaRoles"]);
        assert_eq!(writes[2]["value"]["mediaRoles"], radio["mediaRoles"]);

        let mut track = first(fixture("ls60_qobuz"));
        track["state"] = json!("playing");
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, track)]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        assert!(!speaker.interrupt().await.unwrap());
        assert!(!speaker.resume_interrupted().await.unwrap());
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn kef_live_radio_pause_stops_and_play_replays_the_station() {
        // LS60 (2026-11-14): `pause` on airable radio is HTTP 500 and `play` after `stop`
        // fails; `play` with the stopped stream's `mediaRoles` restarts it.
        let radio = with_replay_path(first(fixture("ls60_airable")));
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, radio.clone())]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(controls_sent(&fake), vec![json!("stop"), json!("play")]);
        assert_eq!(writes[1]["value"]["mediaRoles"], radio["mediaRoles"]);
    }

    #[tokio::test]
    async fn naim_replays_the_station_when_now_playing_cannot_resume() {
        let radio = with_replay_path(first(fixture("muso_vtuner")));
        let (fake, router) = getdata_router(&fake_with(&[
            (PATH_PLAYER_DATA, radio.clone()),
            ("naim:canResume", json!("0")),
        ]));
        let addr = serve(
            fake.clone(),
            router.route("/nowplaying", get(naim_now_playing)),
        )
        .await;
        let speaker = naim_on(&addr);
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        assert_eq!(controls_sent(&fake), vec![json!("stop"), json!("play")]);
        assert_eq!(
            fake.writes.lock().unwrap()[1]["value"]["mediaRoles"],
            radio["mediaRoles"]
        );
    }

    fn kept(speaker: &Stream800) -> Option<LiveStream> {
        speaker.live_stream.lock().unwrap().clone()
    }

    fn keep(speaker: &Stream800, session: Option<&str>) {
        *speaker.live_stream.lock().unwrap() = Some(LiveStream {
            media: json!({"path": "airable:https://example.airable.io/id/radio/1"}),
            session: session.map(str::to_string),
        });
    }

    /// A KEF poll answering `player_data` (on, Wi-Fi input).
    async fn kef_reporting(player_data: Value) -> (Fake, Stream800) {
        let mut fake = kef_fake();
        Arc::get_mut(&mut fake.data)
            .unwrap()
            .insert(PATH_PLAYER_DATA.to_string(), player_data);
        let (fake, router) = getdata_router(&fake);
        let host = serve(fake.clone(), router).await;
        (fake, Stream800::new(&host, Vendor::Kef))
    }

    #[tokio::test]
    async fn station_stopped_by_pause_shows_as_paused_until_another_stream_plays() {
        let radio = with_replay_path(first(fixture("ls60_airable")));
        let (_, playing) = kef_reporting(radio).await;
        let before = playing.status().await.unwrap();
        assert!(before.station.is_some(), "fixture is a replayable station");
        let remembered = playing.last_station.lock().unwrap().clone();
        assert_eq!(remembered.as_ref(), Some(&before));

        let (_, stopped) = kef_reporting(stopped_radio()).await;
        *stopped.last_station.lock().unwrap() = remembered;
        assert_eq!(
            stopped.status().await.unwrap().mode,
            None,
            "KEF without a kept stream cannot restart it"
        );
        keep(&stopped, Some("5058108944"));
        let shown = stopped.status().await.unwrap();
        assert_eq!(shown.mode, Some(Mode::Pause));
        assert_eq!(shown.title, before.title);
        assert_eq!(shown.cover_url, before.cover_url);
        assert_eq!(shown.station, before.station);
        assert_eq!(shown.position_s, 0);

        // A track playing replaces the remembered station.
        let mut track = first(fixture("ls60_qobuz"));
        track["state"] = json!("playing");
        let (_, other) = kef_reporting(track).await;
        *other.last_station.lock().unwrap() = Some(before);
        other.status().await.unwrap();
        assert!(other.last_station.lock().unwrap().is_none());
    }

    #[test]
    fn only_an_empty_stopped_player_on_wifi_shows_the_station() {
        let last = SpeakerStatus {
            mode: Some(Mode::Play),
            source: "radio".into(),
            title: "Radio Paradise".into(),
            volume: 20,
            position_s: 300,
            live: true,
            ..Default::default()
        };
        let stopped = SpeakerStatus {
            volume: 35,
            muted: true,
            source: "wifi".into(),
            ..Default::default()
        };
        let shown = stopped_station_as_paused(&stopped, Some(&last), true).unwrap();
        assert_eq!(shown.mode, Some(Mode::Pause));
        assert_eq!((shown.volume, shown.muted), (35, true), "current volume");
        assert_eq!(shown.source, "radio");
        assert_eq!(shown.position_s, 0);
        assert!(shown.live);

        assert!(stopped_station_as_paused(&stopped, Some(&last), false).is_none());
        assert!(stopped_station_as_paused(&stopped, None, true).is_none());
        let optical = SpeakerStatus {
            source: "optical".into(),
            ..stopped.clone()
        };
        assert!(stopped_station_as_paused(&optical, Some(&last), true).is_none());
        let paused_track = SpeakerStatus {
            mode: Some(Mode::Pause),
            title: "Song".into(),
            ..stopped.clone()
        };
        assert!(stopped_station_as_paused(&paused_track, Some(&last), true).is_none());
    }

    #[tokio::test]
    async fn kept_stream_follows_play_sessions() {
        // ls60_airable plays under playId.timestamp 5058108944.
        let (_, speaker) = kef_reporting(first(fixture("ls60_airable"))).await;

        keep(&speaker, Some("5058108944"));
        speaker.status().await.unwrap();
        assert!(
            kept(&speaker).is_some(),
            "late `playing` read of the stopped session"
        );

        keep(&speaker, None);
        speaker.status().await.unwrap();
        assert_eq!(
            kept(&speaker).unwrap().session.as_deref(),
            Some("5058108944"),
            "a replayed stream adopts the new session"
        );

        keep(&speaker, Some("old"));
        speaker.status().await.unwrap();
        assert!(kept(&speaker).is_none(), "another session plays");
    }

    #[tokio::test]
    async fn standby_and_power_off_drop_the_kept_stream() {
        let (_, speaker) = kef_reporting(first(fixture("ls60_airable"))).await;
        keep(&speaker, Some("5058108944"));
        speaker.power(false).await.unwrap();
        assert!(kept(&speaker).is_none(), "power off");

        let fake = fake_with(&[(
            PATH_KEF_SOURCE,
            json!({"type": "kefPhysicalSource", "kefPhysicalSource": "standby"}),
        )]);
        let (_, router) = getdata_router(&fake);
        let host = serve(fake, router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        keep(&speaker, Some("5058108944"));
        assert_eq!(speaker.status().await.unwrap().power, SpeakerPower::Standby);
        assert!(kept(&speaker).is_none(), "standby");
    }

    #[tokio::test]
    async fn pause_right_after_a_replay_stops_instead_of_toggling() {
        // The speaker still reports the cleared player after the replay.
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, stopped_radio())]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        keep(&speaker, Some("5058108944"));
        speaker.play().await.unwrap();
        speaker.pause().await.unwrap();
        assert_eq!(controls_sent(&fake), vec![json!("play"), json!("stop")]);
        assert!(kept(&speaker).is_some(), "the replayed stream stays kept");
    }

    #[tokio::test]
    async fn failed_replay_keeps_the_stream_for_a_retry() {
        async fn set_data_fails() -> axum::http::StatusCode {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }
        let fake = fake_with(&[(PATH_PLAYER_DATA, stopped_radio())]);
        let router = Router::new()
            .route("/api/getData", get(get_data))
            .route("/api/setData", post(set_data_fails));
        let host = serve(fake, router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        keep(&speaker, Some("5058108944"));
        assert!(speaker.play().await.is_err());
        assert!(kept(&speaker).is_some());
    }

    #[tokio::test]
    async fn failed_naim_resume_falls_back_to_the_kept_stream() {
        async fn now_playing_resume_fails(
            Query(q): Query<HashMap<String, String>>,
        ) -> axum::response::Response {
            use axum::response::IntoResponse;
            if q.contains_key("cmd") {
                return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
            Json(json!({"canResume": "1"})).into_response()
        }
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, stopped_radio())]));
        let addr = serve(
            fake.clone(),
            router.route("/nowplaying", get(now_playing_resume_fails)),
        )
        .await;
        let speaker = naim_on(&addr);
        keep(&speaker, Some("1"));
        speaker.play().await.unwrap();
        assert_eq!(controls_sent(&fake), vec![json!("play")]);
    }

    #[tokio::test]
    async fn kef_stops_live_radio_without_a_replayable_stream() {
        // No `mediaRoles.path`: pause still stops (the toggle is HTTP 500 on an LS60);
        // nothing is kept, so play cannot restart it (logged as a warning).
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            first(fixture("ls60_airable")),
        )]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        speaker.pause().await.unwrap();
        assert_eq!(controls_sent(&fake), vec![json!("stop")]);
        assert!(kept(&speaker).is_none());
    }

    #[tokio::test]
    async fn stop_reuses_the_player_data_it_read() {
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            first(fixture("ls60_airable")),
        )]));
        let host = serve(fake.clone(), router).await;
        Stream800::new(&host, Vendor::Kef).pause().await.unwrap();
        let reads = fake
            .reads
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.as_str() == PATH_PLAYER_DATA)
            .count();
        assert_eq!(reads, 1);
    }

    #[test]
    fn only_live_streams_with_a_path_are_replayable() {
        assert!(replay_media(&with_replay_path(first(fixture("ls60_airable")))).is_some());
        assert!(
            replay_media(&first(fixture("ls60_airable"))).is_none(),
            "no path"
        );
        assert!(
            replay_media(&with_replay_path(first(fixture("ls60_qobuz")))).is_none(),
            "not live"
        );
        for cast in ["ls60_radio", "muso_radio"] {
            let mut stream = with_replay_path(first(fixture(cast)));
            stream["mediaRoles"]["mediaData"]["metaData"]["live"] = json!(true);
            assert!(replay_media(&stream).is_none(), "{cast}: a Cast stream");
        }
    }

    #[tokio::test]
    async fn play_right_after_a_stop_resumes_even_on_a_stale_read() {
        // The speaker still reports the pre-stop `playing` for every read.
        let (fake, speaker) = naim_reporting(first(fixture("muso_vtuner"))).await;
        speaker.pause().await.unwrap();
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        assert_eq!(
            controls_sent(&fake),
            vec![json!("stop"), json!("naim:play")],
            "second pause is a no-op; play takes the resume path"
        );
    }

    #[tokio::test]
    async fn quick_pause_play_after_a_resume_stops_and_resumes_again() {
        let (fake, speaker) = naim_reporting(first(fixture("muso_vtuner"))).await;
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        speaker.pause().await.unwrap();
        speaker.play().await.unwrap();
        assert_eq!(
            controls_sent(&fake),
            vec![
                json!("stop"),
                json!("naim:play"),
                json!("stop"),
                json!("naim:play")
            ]
        );
    }

    #[tokio::test]
    async fn pause_after_resuming_a_track_pauses_instead_of_stopping() {
        // `/nowplaying` resumed a Qobuz session: pausable, so it must not be stopped.
        let (fake, speaker) = naim_reporting(first(fixture("muso_qobuz"))).await;
        speaker.remember("playing", None);
        speaker.pause().await.unwrap();
        assert_eq!(controls_sent(&fake), vec![json!("pause")]);
    }

    #[tokio::test]
    async fn naim_play_without_now_playing_api_is_ignored() {
        // No `/nowplaying` route: the lookup fails, play is skipped rather than an error.
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, stopped_radio())]));
        let addr = serve(fake.clone(), router).await;
        naim_on(&addr).play().await.unwrap();
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn kef_ignores_play_on_a_cleared_player() {
        let (fake, router) = getdata_router(&fake_with(&[(PATH_PLAYER_DATA, stopped_radio())]));
        let host = serve(fake.clone(), router).await;
        Stream800::new(&host, Vendor::Kef).play().await.unwrap();
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn volume_up_on_a_muted_speaker_unmutes_it() {
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_MUTE,
            json!({"type": "bool_", "bool_": true}),
        )]));
        let host = serve(fake.clone(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);

        speaker.set_volume(0).await.unwrap();
        speaker.set_volume(30).await.unwrap();
        let paths: Vec<Value> = fake
            .writes
            .lock()
            .unwrap()
            .iter()
            .map(|w| w["path"].clone())
            .collect();
        assert_eq!(
            paths,
            vec![json!(PATH_VOLUME), json!(PATH_VOLUME), json!(PATH_MUTE)],
            "volume 0 leaves mute alone; a non-zero level unmutes"
        );
        assert_eq!(
            fake.writes.lock().unwrap()[2]["value"]["bool_"],
            json!(false)
        );
    }

    #[tokio::test]
    async fn naim_without_power_api_still_reports_on() {
        let (fake, router) = getdata_router(&fake_with(&[
            (PATH_PLAYER_DATA, first(fixture("muso_vtuner"))),
            (PATH_VOLUME, json!({"type": "i32_", "i32_": 23})),
        ]));
        let addr = serve(fake, router).await;
        // The fake has no `/power` route, like a Naim whose port 15081 does not answer.
        // The poll must still succeed.
        let speaker = naim_on(&addr);
        let status = speaker.status().await.unwrap();
        assert_eq!(status.power, SpeakerPower::On);
        assert_eq!(status.title, "Radio Paradise - Main Mix");
    }

    #[test]
    fn play_mode_names_round_trip() {
        for (name, shuffle, repeat) in PLAY_MODES {
            let mode = PlayMode { repeat, shuffle };
            let value = json!({"type": "playerPlayMode", "playerPlayMode": name});
            assert_eq!(parse_play_mode(&value), Some(mode), "{name}");
            assert_eq!(play_mode_value(mode), value);
        }
        assert_eq!(parse_play_mode(&json!({"playerPlayMode": "party"})), None);
        assert_eq!(parse_play_mode(&json!({})), None);
    }

    #[tokio::test]
    async fn naim_reads_and_sets_repeat_and_shuffle() {
        let (fake, router) = getdata_router(&fake_with(&[
            (PATH_PLAYER_DATA, first(fixture("muso_vtuner"))),
            (PATH_VOLUME, json!({"type": "i32_", "i32_": 23})),
            (
                PATH_PLAY_MODE,
                json!({"type": "playerPlayMode", "playerPlayMode": "shuffleRepeatAll"}),
            ),
        ]));
        let addr = serve(fake.clone(), router).await;
        let speaker = naim_on(&addr);
        assert_eq!(
            speaker.status().await.unwrap().play_mode,
            Some(PlayMode {
                repeat: RepeatMode::All,
                shuffle: true
            })
        );
        speaker
            .set_play_mode(PlayMode {
                repeat: RepeatMode::One,
                shuffle: false,
            })
            .await
            .unwrap();
        let writes = fake.writes.lock().unwrap().clone();
        assert_eq!(
            writes.last().unwrap(),
            &json!({"path": PATH_PLAY_MODE, "role": "value",
                    "value": {"type": "playerPlayMode", "playerPlayMode": "repeatOne"}})
        );
    }

    #[tokio::test]
    async fn kef_poll_reads_the_source_once() {
        let fake = kef_fake();
        let (fake, router) = getdata_router(&fake);
        let host = serve(fake.clone(), router).await;
        Stream800::new(&host, Vendor::Kef).status().await.unwrap();
        let source_reads = fake
            .reads
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.as_str() == PATH_KEF_SOURCE)
            .count();
        assert_eq!(source_reads, 1);
    }

    #[tokio::test]
    async fn kef_wakes_to_the_last_input_or_wifi() {
        let (fake, router) = getdata_router(&fake_with(&[
            (
                PATH_KEF_SOURCE,
                json!({"type": "kefPhysicalSource", "kefPhysicalSource": "tv"}),
            ),
            (
                PATH_PLAYER_DATA,
                json!({"state": "playing", "trackRoles": {"title": "TV"}}),
            ),
            (PATH_VOLUME, json!({"type": "i32_", "i32_": 20})),
        ]));
        let host = serve(fake.clone(), router).await;

        let fresh = Stream800::new(&host, Vendor::Kef);
        fresh.power(true).await.unwrap();
        let seen_tv = Stream800::new(&host, Vendor::Kef);
        seen_tv.status().await.unwrap();
        seen_tv.power(true).await.unwrap();

        let targets: Vec<Value> = fake
            .writes
            .lock()
            .unwrap()
            .iter()
            .map(|w| w["value"]["kefPhysicalSource"].clone())
            .collect();
        assert_eq!(targets, vec![json!("wifi"), json!("tv")]);
    }

    #[tokio::test]
    async fn play_after_standby_with_nothing_to_resume_sends_nothing() {
        let (fake, router) = getdata_router(&fake_with(&[(
            PATH_PLAYER_DATA,
            json!({"state": "stopped", "trackRoles": {},
                   "error": "Directory is empty. No playable items found."}),
        )]));
        let host = serve(fake.clone(), router).await;
        Stream800::new(&host, Vendor::Kef).play().await.unwrap();
        assert!(fake.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_path_is_an_error() {
        let router = Router::new().route("/api/getData", get(get_data));
        let host = serve(Fake::default(), router).await;
        let speaker = Stream800::new(&host, Vendor::Kef);
        assert!(speaker.status().await.is_err());
    }
}

/// Read-only check against a real speaker:
/// `STREAM800_LIVE=192.168.50.209:kef cargo test live_status -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real speaker on the LAN"]
async fn live_status() {
    let spec = std::env::var("STREAM800_LIVE").expect("STREAM800_LIVE=host:kef|naim");
    let (host, vendor) = spec.split_once(':').expect("host:vendor");
    let vendor = if vendor == "naim" {
        Vendor::Naim
    } else {
        Vendor::Kef
    };
    let status = Stream800::new(host, vendor).status().await.unwrap();
    println!("{status:#?}");
}

/// Sets repeat and shuffle on a real speaker through each play mode and back to `normal`
/// (a KEF with firmware 3.0 goes through its authenticated API on port 4430):
/// `STREAM800_PLAYMODE=<host>:kef|naim cargo test live_play_mode -- --ignored --nocapture`
#[tokio::test]
#[ignore = "changes a real speaker's play mode, then sets it back to normal"]
async fn live_play_mode() {
    let spec = std::env::var("STREAM800_PLAYMODE").expect("STREAM800_PLAYMODE=host:kef|naim");
    let (host, vendor) = spec.split_once(':').expect("host:vendor");
    let vendor = if vendor == "naim" {
        Vendor::Naim
    } else {
        Vendor::Kef
    };
    let speaker = Stream800::new(host, vendor);
    let read = || async { parse_play_mode(&speaker.get_data(PATH_PLAY_MODE).await.unwrap()) };
    println!("before: {:?}", read().await);
    let modes = PLAY_MODES
        .iter()
        .map(|&(_, shuffle, repeat)| PlayMode { repeat, shuffle })
        .skip(1)
        .chain([PlayMode::default()]);
    for mode in modes {
        speaker.set_play_mode(mode).await.unwrap();
        let now = read().await;
        println!("set {mode:?}: reads {now:?}");
        assert_eq!(now, Some(mode));
    }
}

/// Browses Qobuz on a real speaker the way the Loxone App's home folders and search do
/// (read-only): `STREAM800_QOBUZ=<host>:kef|naim [STREAM800_QOBUZ_QUERY=<text>] cargo test
/// live_qobuz_folders -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real speaker on the LAN"]
async fn live_qobuz_folders() {
    let spec = std::env::var("STREAM800_QOBUZ").expect("STREAM800_QOBUZ=host:kef|naim");
    let (host, vendor) = spec.split_once(':').expect("host:vendor");
    let vendor = if vendor == "naim" {
        Vendor::Naim
    } else {
        Vendor::Kef
    };
    let speaker = Stream800::new(host, vendor);
    let mut paths: Vec<String> = [
        "qobuz:/featured/playlists",
        "qobuz:/featured/albums",
        "qobuz:/user/playlists/",
        "qobuz:/user/favourites/tracks",
        "qobuz:/user/favourites/albums",
        "qobuz:/user/favourites/artists",
        "qobuz:/user/purchases/albums",
        "qobuz:/artist?id=41259",
    ]
    .map(String::from)
    .to_vec();
    let query = std::env::var("STREAM800_QOBUZ_QUERY").unwrap_or_else(|_| "abbey road".into());
    for kind in crate::qobuz::SEARCH_KINDS {
        paths.push(crate::qobuz::search_path(kind, &query).unwrap());
    }
    for path in paths {
        match speaker.browse(&path, 0, 3).await {
            Ok(page) => {
                let items: Vec<String> = page
                    .rows
                    .iter()
                    .map(|row| {
                        let item = crate::qobuz::browse_item(row, 0, &|u| u.to_string());
                        format!("{} [{}]", item.name, item.id)
                    })
                    .collect();
                println!("{path}: {} — {items:?}", page.total);
            }
            Err(e) => println!("{path}: error {e}"),
        }
    }
}

/// Plays a Qobuz item on a real speaker, as the Loxone App's `serviceplay` does (starts
/// playback): `STREAM800_QOBUZ=<host>:kef|naim STREAM800_QOBUZ_ITEM=qobuz:playlist:<id>
/// cargo test live_qobuz_play -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real speaker on the LAN; starts playback"]
async fn live_qobuz_play() {
    let spec = std::env::var("STREAM800_QOBUZ").expect("STREAM800_QOBUZ=host:kef|naim");
    let (host, vendor) = spec.split_once(':').expect("host:vendor");
    let vendor = if vendor == "naim" {
        Vendor::Naim
    } else {
        Vendor::Kef
    };
    let item = std::env::var("STREAM800_QOBUZ_ITEM").expect("STREAM800_QOBUZ_ITEM=qobuz:…");
    let media = crate::qobuz::media_for(&item, None).expect("a qobuz item");
    let speaker = Stream800::new(host, vendor);
    speaker.play_item(&media).await.unwrap();
    println!(
        "played {item}; airable base found: {}",
        speaker.airable_base.lock().unwrap().is_some()
    );
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status = speaker.status().await.unwrap();
        println!(
            "mode={:?} title={:?} artist={:?} track={:?}",
            status.mode,
            status.title,
            status.artist,
            crate::qobuz::track_audiopath(&status.track_path)
        );
    }
}

/// Plays on a real speaker (wakes it if asleep): a station from a saved `mediaRoles` file.
/// `STREAM800_WAKE=<ip>:kef|naim STREAM800_MEDIA=station.json cargo test live_wake_and_play
/// -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real speaker on the LAN; starts playback"]
async fn live_wake_and_play() {
    let spec = std::env::var("STREAM800_WAKE").expect("STREAM800_WAKE=host:kef|naim");
    let (host, vendor) = spec.split_once(':').expect("host:vendor");
    let vendor = if vendor == "naim" {
        Vendor::Naim
    } else {
        Vendor::Kef
    };
    let file = std::env::var("STREAM800_MEDIA").expect("STREAM800_MEDIA=<mediaRoles json>");
    let media: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let speaker = Stream800::new(host, vendor);
    let started = Instant::now();
    let before = speaker.status().await;
    println!(
        "{:>5.1}s before: {:?}",
        started.elapsed().as_secs_f32(),
        before.map(|s| (s.power, s.mode))
    );
    let played = speaker.play_station(&media).await;
    println!(
        "{:>5.1}s play_station: {played:?}",
        started.elapsed().as_secs_f32()
    );
    for _ in 0..8 {
        let status = speaker.status().await.unwrap();
        println!(
            "{:>5.1}s {:?} {:?} {:?}",
            started.elapsed().as_secs_f32(),
            status.power,
            status.mode,
            status.title
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Reads the zone queue a real speaker would get: the list it plays from, its rows, and the
/// playing track's row. Start a Qobuz album or playlist from the Loxone App first:
/// `STREAM800_QUEUE=<host>:kef|naim cargo test live_queue -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real speaker playing a Qobuz album or playlist"]
async fn live_queue() {
    let spec = std::env::var("STREAM800_QUEUE").expect("STREAM800_QUEUE=host:kef|naim");
    let (host, vendor) = spec.split_once(':').expect("host:vendor");
    let vendor = if vendor == "naim" {
        Vendor::Naim
    } else {
        Vendor::Kef
    };
    let speaker = Stream800::new(host, vendor);
    let status = speaker.status().await.unwrap();
    println!("list {:?}, track {:?}", status.list_path, status.track_path);
    assert!(
        !status.list_path.is_empty(),
        "the speaker plays from no Qobuz list"
    );
    let mut rows = Vec::new();
    loop {
        let page = speaker
            .browse(&status.list_path, rows.len(), 100)
            .await
            .unwrap();
        let read = page.rows.len();
        rows.extend(page.rows);
        if read == 0 || rows.len() >= page.total.min(1000) {
            break;
        }
    }
    crate::zone_queue::set_list(9901, &status.list_path, &rows, &|url| url.to_string());
    let (items, total, _) = crate::zone_queue::page(9901, 0, 1000);
    for item in &items {
        println!(
            "{} {} {}  {} — {}",
            item["qindex"], item["unique_id"], item["duration"], item["title"], item["artist"]
        );
    }
    let shuffle = status.play_mode.is_some_and(|m| m.shuffle);
    let playing = crate::zone_queue::observe(9901, &status.list_path, &status.track_path, shuffle);
    println!("{total} rows; playing {playing:?}");
    assert!(playing.is_some(), "the playing track is not in the list");
}

/// A KEF's airable radio search, read-only (nothing plays):
/// `STREAM800_RADIO=<host> STREAM800_RADIO_QUERY="radio paradise" cargo test live_radio_search -- --ignored --nocapture`
#[tokio::test]
#[ignore = "needs a real KEF (W2) speaker"]
async fn live_radio_search() {
    let host = std::env::var("STREAM800_RADIO").expect("STREAM800_RADIO=host");
    let query = std::env::var("STREAM800_RADIO_QUERY").unwrap_or_else(|_| "npo radio 2".into());
    let speaker = Stream800::new(&host, Vendor::Kef);
    let started = std::time::Instant::now();
    let hits = speaker.search_radio(&query, 5).await.unwrap();
    println!("{} hits in {:?}", hits.len(), started.elapsed());
    for hit in &hits {
        println!("{} | {}", hit.id, hit.name);
    }
    assert!(!hits.is_empty(), "no stations for {query:?}");
}
