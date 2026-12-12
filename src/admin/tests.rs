use super::*;
use crate::config::PlayerMapping;

fn basic(user_pass: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let value = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(user_pass)
    );
    headers.insert(header::AUTHORIZATION, value.parse().unwrap());
    headers
}

#[test]
fn login_needs_user_admin_and_the_password() {
    assert!(login_ok(&basic("admin:secret"), "secret"));
    assert!(!login_ok(&basic("admin:wrong"), "secret"));
    assert!(!login_ok(&basic("root:secret"), "secret"));
    assert!(!login_ok(&HeaderMap::new(), "secret"));
    let mut bearer = HeaderMap::new();
    bearer.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
    assert!(!login_ok(&bearer, "secret"));
}

#[test]
fn update_state_follows_the_github_compare() {
    let date = json!("2026-12-05T10:00:00Z");
    let ahead = json!({"status": "ahead", "ahead_by": 3});
    let result = update_state("abc", "def", date.clone(), &ahead);
    assert_eq!(result["state"], "available");
    assert_eq!(result["commits_behind"], 3);
    let same = json!({"status": "identical", "ahead_by": 0});
    assert_eq!(
        update_state("abc", "abc", date.clone(), &same)["state"],
        "up_to_date"
    );
    // A local build that main does not contain.
    let diverged = json!({"status": "diverged", "ahead_by": 1});
    assert_eq!(
        update_state("abc", "def", date, &diverged)["state"],
        "unknown"
    );
}

#[test]
fn backup_names_keep_the_original_name() {
    assert_eq!(
        backup_path(Path::new("/data/private.pem"), 42),
        PathBuf::from("/data/private.pem.bak-42")
    );
}

fn paired_with_a_zone() -> AudioserverConfigFile {
    let mut file = AudioserverConfigFile::default();
    file.loxone.crc32 = "deadbeef".into();
    file.loxone.state = json!([{"504F94000002": {}}]);
    file.audioserver.players = vec![PlayerMapping {
        player_id: 1,
        name: "Living".into(),
        speaker_id: Some("ls60w-444ca1e2".into()),
        cast_device_id: Some("cast-1".into()),
        ..Default::default()
    }];
    file
}

#[test]
fn unpair_forgets_the_miniserver_and_keeps_the_zones() {
    AudioserverConfigFile::with_test_disk(|config| {
        AudioserverConfigFile::reset_cache_for_test(paired_with_a_zone());
        AudioserverConfigFile::update(|_| Ok(())).unwrap();
        let key = config.with_file_name("private.pem");
        std::fs::write(&key, "key").unwrap();

        reset_files(&config, &key, 7, false).unwrap();

        let file = AudioserverConfigFile::get();
        assert_eq!(file.loxone, crate::config::LoxonePersist::default());
        assert_eq!(file.audioserver.players.len(), 1);
        assert!(!key.exists());
        assert_eq!(
            std::fs::read_to_string(backup_path(&key, 7)).unwrap(),
            "key"
        );
        assert!(!backup_path(&config, 7).exists());
    });
}

#[test]
fn factory_reset_also_drops_the_zones_and_keeps_a_backup() {
    AudioserverConfigFile::with_test_disk(|config| {
        AudioserverConfigFile::reset_cache_for_test(paired_with_a_zone());
        AudioserverConfigFile::update(|_| Ok(())).unwrap();
        let key = config.with_file_name("private.pem");

        reset_files(&config, &key, 8, true).unwrap();

        assert!(AudioserverConfigFile::get().audioserver.players.is_empty());
        // The disk copy must not bring the zones back on the next save.
        AudioserverConfigFile::update(|_| Ok(())).unwrap();
        assert!(AudioserverConfigFile::get().audioserver.players.is_empty());
        let backup = std::fs::read_to_string(backup_path(&config, 8)).unwrap();
        assert!(backup.contains("ls60w-444ca1e2"));
    });
}

// ---------- routes ----------

fn app_config() -> AppConfig {
    AppConfig::new("504F94000002".into(), None, None, None).unwrap()
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// The admin routes with a fake coordinator that answers one command with `answer`.
async fn with_fake_coordinator(
    settings: Settings,
    answer: impl FnOnce(IoCommand) + Send + 'static,
) -> String {
    let (tx, mut rx) = mpsc::channel(4);
    tokio::spawn(async move {
        if let Some(command) = rx.recv().await {
            answer(command);
        }
    });
    serve(router_with(settings, app_config(), tx)).await
}

#[tokio::test]
async fn the_page_is_html() {
    let base = with_fake_coordinator(Settings::default(), |_| {}).await;
    let response = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    assert!(response.text().await.unwrap().contains("<nav id=\"tabs\">"));
}

#[tokio::test]
async fn a_password_protects_every_route() {
    let settings = Settings {
        port: None,
        password: Some("secret".into()),
    };
    let base = with_fake_coordinator(settings, |_| {}).await;
    let client = reqwest::Client::new();
    for path in ["/", "/api/logs"] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), 401, "{path}");
        assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
    }
    let response = client
        .get(format!("{base}/api/logs"))
        .basic_auth("admin", Some("secret"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[test]
fn the_page_answers_to_lan_names_only() {
    let config = app_config();
    for host in [
        "192.168.1.20",
        "192.168.1.20:7091",
        "[fe80::1]:80",
        "audioserver",
        "audioserver.local:80",
        "speakers.home.arpa",
        "localhost:8080",
        "audioserver.local.",
        "audioserver.fritz.box",
        "audioserver.localdomain:80",
    ] {
        assert!(allowed_host(host, &config), "{host}");
    }
    for host in [
        "rebind.example.com",
        "rebind.example.com.",
        "evil.example:80",
        "",
        ".",
    ] {
        assert!(!allowed_host(host, &config), "{host}");
    }
}

#[test]
fn origins_match_on_scheme_name_and_port() {
    assert!(same_origin("http://192.168.1.20", "192.168.1.20"));
    assert!(same_origin("http://192.168.1.20:80", "192.168.1.20"));
    assert!(same_origin("http://Audioserver:7091", "audioserver:7091"));
    assert!(!same_origin("http://192.168.1.20:7091", "192.168.1.20"));
    // `Host` carries no scheme: an HTTPS proxy in front is the same page.
    assert!(same_origin("https://192.168.1.20", "192.168.1.20"));
    assert!(!same_origin("https://192.168.1.20:7091", "192.168.1.20"));
    assert!(!same_origin("ftp://192.168.1.20", "192.168.1.20"));
    assert!(!same_origin("null", "192.168.1.20"));
}

#[tokio::test]
async fn other_sites_and_names_are_refused() {
    let base = with_fake_coordinator(Settings::default(), |_| {}).await;
    let client = reqwest::Client::new();
    // A page that rebound its name to this address.
    let rebound = client
        .get(format!("{base}/api/status"))
        .header(header::HOST, "rebind.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(rebound.status(), 403);
    // A change sent from another site's page.
    let cross_site = client
        .post(format!("{base}/api/factory-reset"))
        .header(header::ORIGIN, "http://192.168.1.66")
        .json(&json!({"confirm": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_site.status(), 403);
    // Another port on the same address (the 7091 relay) is another site too.
    let host = base.trim_start_matches("http://");
    let other_port = format!("http://{}:7091", host.split(':').next().unwrap());
    let from_relay = client
        .post(format!("{base}/api/unpair"))
        .header(header::ORIGIN, other_port)
        .json(&json!({"confirm": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(from_relay.status(), 403);
    // Its own page: let through (and refused for the missing confirmation).
    let own = client
        .post(format!("{base}/api/factory-reset"))
        .header(header::ORIGIN, base.as_str())
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(own.status(), 400);
}

#[tokio::test]
async fn a_zone_change_goes_to_the_coordinator() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let base = with_fake_coordinator(Settings::default(), move |command| {
        if let IoCommand::SetZoneBinding {
            player_id,
            binding,
            reply,
        } = command
        {
            let _ = seen_tx.send((player_id, binding));
            let _ = reply.send(Err("zone 6 is not in the Loxone configuration".into()));
        }
    })
    .await;
    let response = reqwest::Client::new()
        .put(format!("{base}/api/zones/6"))
        .json(&json!({"speaker_host": "10.0.0.30", "speaker_kind": "kef_legacy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(response.text().await.unwrap().contains("zone 6"));
    let (player_id, binding) = seen_rx.await.unwrap();
    assert_eq!(player_id, 6);
    assert_eq!(binding.speaker_kind.as_deref(), Some("kef_legacy"));
}

#[tokio::test]
async fn music_settings_go_to_the_coordinator() {
    let (seen_tx, seen_rx) = oneshot::channel();
    let base = with_fake_coordinator(Settings::default(), move |command| {
        if let IoCommand::SetMusicSettings { settings, reply } = command {
            let _ = seen_tx.send(settings);
            let _ = reply.send(Err("speaker lsx is not used by a zone".into()));
        }
    })
    .await;
    let response = reqwest::Client::new()
        .put(format!("{base}/api/music"))
        .json(&json!({"qobuz_enabled": false, "qobuz_browse_speaker": "lsx"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(response
        .text()
        .await
        .unwrap()
        .contains("not used by a zone"));
    let settings = seen_rx.await.unwrap();
    assert_eq!(settings.qobuz_enabled, Some(false));
    assert_eq!(
        settings.tunein_enabled, None,
        "absent fields stay as they are"
    );
    assert_eq!(settings.qobuz_browse_speaker.as_deref(), Some("lsx"));
}

#[tokio::test]
async fn actions_need_a_confirmation() {
    let base = with_fake_coordinator(Settings::default(), |_| {}).await;
    let client = reqwest::Client::new();
    for path in ["restart", "unpair", "factory-reset"] {
        let response = client
            .post(format!("{base}/api/{path}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{path}");
    }
}

#[tokio::test]
async fn logs_download_as_a_file() {
    let base = with_fake_coordinator(Settings::default(), |_| {}).await;
    let response = reqwest::get(format!("{base}/api/logs?download=1"))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.headers()[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .contains("loxone-audioserver.log"));
}

#[tokio::test]
async fn network_reports_the_ports() {
    let settings = Settings {
        port: Some(8080),
        password: None,
    };
    let base = with_fake_coordinator(settings, |_| {}).await;
    let network: Value = reqwest::get(format!("{base}/api/network"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(network["ports"]["remote"], 7091);
    assert_eq!(network["ports"]["admin"], 8080);
    assert!(network["interface"]["dns"].is_array());
}

/// Status and a zone change through the real coordinator.
#[tokio::test]
async fn status_and_binding_through_the_coordinator() {
    let _config = AudioserverConfigFile::lock_for_test();
    let (tx, rx) = mpsc::channel(8);
    let (events, _) = tokio::sync::broadcast::channel(8);
    let hw = crate::coordinator::new_hw_channel_ids();
    let coordinator_config = app_config();
    tokio::spawn(async move {
        let _ = crate::coordinator::run(coordinator_config, rx, mpsc::channel(8), events, hw).await;
    });
    let base = serve(router_with(Settings::default(), app_config(), tx)).await;

    let status: Value = reqwest::get(format!("{base}/api/status"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["audioserver"]["serial"], "504F94000002");
    assert_eq!(status["miniserver"]["paired"], false);
    assert!(status["diagnosis"]["zones"].is_array());

    // Not paired: there are no Loxone zones to bind.
    let response = reqwest::Client::new()
        .put(format!("{base}/api/zones/1"))
        .json(&json!({"cast_device_id": "cast-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
}

/// A cover asked for on the admin port (the App's direct load of a port-less cover URL) is
/// sent to the same relay on 7091 of our own host, query and all, without a login.
#[test]
fn an_imgcache_cover_is_redirected_to_7091() {
    let uri: axum::http::Uri =
        "/imgcache/cors-proxy?url=https%3A%2F%2Fcdn%2Fa.jpg&id=x&sig=ab&viaproxy=u"
            .parse()
            .unwrap();
    let response = super::imgcache_redirect("192.168.1.50", &uri);
    assert_eq!(
        response.status(),
        axum::http::StatusCode::TEMPORARY_REDIRECT
    );
    assert_eq!(
        response.headers()["location"],
        "http://192.168.1.50:7091/imgcache/cors-proxy?url=https%3A%2F%2Fcdn%2Fa.jpg&id=x&sig=ab&viaproxy=u"
    );
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
}
