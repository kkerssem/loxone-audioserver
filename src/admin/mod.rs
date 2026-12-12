//! Admin web page: status, zone ↔ speaker / Cast mapping, network, actions.
//!
//! Served on its own port (default 80, where the Loxone App's "Admin interface" link points)
//! and under `/admin/` on 7091. One embedded page ([`PAGE`]) talks to a small JSON API; every
//! change goes through the coordinator as an [`IoCommand`].

pub(crate) mod logs;
mod network;

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{Path as UrlPath, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, Notify};
use tracing::{error, info, warn};

use crate::{
    app_config::AppConfig,
    config::{AudioserverConfigFile, Keep, ZoneBinding, ZoneConfig},
    net_util::{header_host, is_ip_host},
    remote::IoCommand,
};

const PAGE: &str = include_str!("page.html");

/// Public repository the update check compares the running build with.
const REPO: &str = "kkerssem/loxone-audioserver";

/// Commit the binary was built from (`AUDIOSERVER_GIT_SHA` at build time; the image sets it).
fn git_sha() -> Option<&'static str> {
    option_env!("AUDIOSERVER_GIT_SHA").filter(|sha| !sha.trim().is_empty())
}

/// Default port of the admin page: where a real Audioserver serves its web interface.
pub(crate) const DEFAULT_PORT: u16 = 80;

/// Login and port, set once at startup.
#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    /// `None`: the page is served on 7091 only.
    pub port: Option<u16>,
    /// Basic-auth password for user `admin`; `None` leaves the page open on the LAN.
    pub password: Option<String>,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

pub(crate) fn init(settings: Settings) {
    // The page is also at /admin/ on 7091, so this holds whether or not it has its own port.
    if settings.password.is_none() {
        warn!(api = "admin", "admin page has no password; anyone on the LAN can reset the audioserver (set AUDIOSERVER_ADMIN_PASSWORD)");
    }
    let _ = SETTINGS.set(settings);
}

impl Settings {
    /// The admin port set at startup.
    pub(crate) fn port_from_init() -> Option<u16> {
        settings().port
    }
}

fn settings() -> Settings {
    SETTINGS.get().cloned().unwrap_or_default()
}

/// When the Miniserver last sent its configuration (this run only).
static LAST_CONFIG: LazyLock<Mutex<Option<SystemTime>>> = LazyLock::new(|| Mutex::new(None));

pub(crate) fn note_config_received() {
    *LAST_CONFIG.lock().unwrap_or_else(|e| e.into_inner()) = Some(SystemTime::now());
}

static RESTART: Notify = Notify::const_new();

/// Resolves once the admin page asked for a restart (the daemon then exits; the container's
/// restart policy starts it again).
pub(crate) async fn restart_requested() {
    RESTART.notified().await;
}

fn request_restart() {
    tokio::spawn(async {
        // Let the answer reach the browser first.
        tokio::time::sleep(Duration::from_millis(500)).await;
        RESTART.notify_one();
    });
}

#[derive(Clone)]
struct AdminState {
    app_config: AppConfig,
    from_api: mpsc::Sender<IoCommand>,
    settings: Settings,
    http: reqwest::Client,
}

/// The admin routes, with their own state; nest or serve them as they are.
pub(crate) fn router<S>(app_config: AppConfig, from_api: mpsc::Sender<IoCommand>) -> Router<S> {
    router_with(settings(), app_config, from_api)
}

fn router_with<S>(
    settings: Settings,
    app_config: AppConfig,
    from_api: mpsc::Sender<IoCommand>,
) -> Router<S> {
    let state = AdminState {
        app_config,
        from_api,
        settings,
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .user_agent("loxone-audioserver")
            .build()
            .expect("http client"),
    };
    Router::new()
        .route("/", get(page))
        .route("/api/status", get(status))
        .route("/api/zones/{player_id}", put(set_zone))
        .route("/api/rescan", post(rescan))
        .route("/api/music", put(set_music))
        .route("/api/network", get(network))
        .route("/api/update", get(update_check))
        .route("/api/logs", get(logs_text))
        .route("/api/restart", post(restart))
        .route("/api/unpair", post(unpair))
        .route("/api/factory-reset", post(factory_reset))
        .layer(middleware::from_fn_with_state(state.clone(), require_login))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            same_site_only,
        ))
        .with_state(state)
}

/// Serve the admin page on its own port until the task is aborted.
pub(crate) async fn start(port: u16, app_config: AppConfig, from_api: mpsc::Sender<IoCommand>) {
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            warn!(port, api = "admin", error = %e, "admin page port unavailable; use /admin/ on 7091");
            return;
        }
    };
    info!(port, api = "admin", "admin page listening");
    let relay_host = app_config.public_host.clone();
    let app: Router = router(app_config, from_api)
        // Outside the login: the App loads covers here (no port in their URL).
        .route(
            crate::zone_enrich::IMGCACHE_RELAY_PATH,
            get(move |uri: axum::http::Uri| async move { imgcache_redirect(&relay_host, &uri) }),
        );
    if let Err(e) = axum::serve(listener, app).await {
        error!(port, api = "admin", error = %e, "admin page stopped");
    }
}

/// A cover asked for on this port (the App's direct try of a port-less cover URL) goes to
/// the same relay on 7091. The host is ours, never the request's `Host`.
fn imgcache_redirect(public_host: &str, uri: &axum::http::Uri) -> Response {
    let query = uri.query().map(|q| format!("?{q}")).unwrap_or_default();
    let location = format!(
        "{}{}{query}",
        crate::net_util::cover_proxy_base_url(public_host),
        crate::zone_enrich::IMGCACHE_RELAY_PATH
    );
    (
        StatusCode::TEMPORARY_REDIRECT,
        [
            (header::LOCATION, location),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".to_string()),
        ],
    )
        .into_response()
}

// ---------- login ----------

/// Refuses requests a web page in a LAN browser could make: one reached by an internet name
/// (a page that rebinds its own name to this address arrives with that name in `Host`), and a
/// change sent from another site (`Origin` not this host). Without it a page could factory
/// reset or unpair the audioserver while the admin page has no password.
async fn same_site_only(State(state): State<AdminState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !allowed_host(host, &state.app_config) {
        warn!(api = "admin", %host, "admin page refused a request for another host name");
        return StatusCode::FORBIDDEN.into_response();
    }
    let reads = matches!(*request.method(), Method::GET | Method::HEAD);
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if !reads && origin.is_some_and(|o| !same_origin(o, host)) {
        warn!(api = "admin", origin = %origin.unwrap_or_default(), "admin page refused a change from another site");
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

/// Whether `origin` (`scheme://host[:port]`) is the page at `host` (`host[:port]`): scheme,
/// name and port all count, so another port on this address (7091) is another site.
fn same_origin(origin: &str, host: &str) -> bool {
    let Some((scheme, authority)) = origin.trim().split_once("://") else {
        return false;
    };
    let default_port = match scheme.to_ascii_lowercase().as_str() {
        "http" => ":80",
        "https" => ":443",
        _ => return false,
    };
    let normalize = |value: &str| {
        let value = value.trim().trim_end_matches('/').to_ascii_lowercase();
        value
            .strip_suffix(default_port)
            .map(str::to_string)
            .unwrap_or(value)
    };
    normalize(authority) == normalize(host)
}

/// Whether the page may be reached by this `Host`: an address, a name without dots, a
/// local-only domain, or the configured host name or public host. An internet name is not
/// one: only a rebinding page arrives with it.
fn allowed_host(host: &str, app_config: &AppConfig) -> bool {
    // A fully qualified name may end in a dot (`audioserver.local.`).
    let name = header_host(host);
    let name = name.strip_suffix('.').unwrap_or(&name);
    if name.is_empty() {
        return false;
    }
    if is_ip_host(host) || !name.contains('.') {
        return true;
    }
    const LOCAL_SUFFIXES: [&str; 7] = [
        ".local",
        ".lan",
        ".home",
        ".internal",
        ".home.arpa",
        ".localdomain",
        ".fritz.box",
    ];
    LOCAL_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        || name == header_host(&app_config.public_host)
        || name == app_config.hostname.to_ascii_lowercase()
}

async fn require_login(State(state): State<AdminState>, request: Request, next: Next) -> Response {
    let Some(password) = state.settings.password else {
        return next.run(request).await;
    };
    if login_ok(request.headers(), &password) {
        return next.run(request).await;
    }
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Loxone Audioserver\", charset=\"UTF-8\""),
    );
    response
}

/// Basic auth as user `admin`. Digests are compared, so the time taken says nothing about
/// how much of the password matched.
fn login_ok(headers: &HeaderMap, password: &str) -> bool {
    let Some(given) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|v| {
            base64::engine::general_purpose::STANDARD
                .decode(v.trim())
                .ok()
        })
    else {
        return false;
    };
    let expected = format!("admin:{password}");
    Sha256::digest(&given) == Sha256::digest(expected.as_bytes())
}

// ---------- page and status ----------

async fn page() -> Html<&'static str> {
    Html(PAGE)
}

/// The coordinator's diagnosis report; `None` while it does not answer.
async fn diagnosis(state: &AdminState) -> Option<Value> {
    let (reply, rx) = oneshot::channel();
    state
        .from_api
        .send(IoCommand::Diagnosis(reply))
        .await
        .ok()?;
    let report = rx.await.ok()?;
    Some(serde_json::to_value(report).unwrap_or(Value::Null))
}

fn unavailable() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "audioserver is not ready").into_response()
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Everything the General and Zones tabs show.
fn status_json(state: &AdminState, diagnosis: Value) -> Value {
    let (app_config, settings) = (&state.app_config, &state.settings);
    let file = AudioserverConfigFile::get();
    let ours = file
        .loxone_state()
        .and_then(|cfg| crate::config::audioserver_config(&cfg, &app_config.serial).cloned());
    let bindings: BTreeMap<usize, ZoneBinding> = file
        .audioserver
        .players
        .iter()
        .map(|p| (p.player_id, file.audioserver.binding(p.player_id)))
        .collect();
    let last_config = *LAST_CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    json!({
        "audioserver": {
            "name": app_config.display_name,
            "version": app_config.version,
            "git_sha": git_sha(),
            "serial": app_config.serial,
            "hostname": app_config.hostname,
            "public_host": app_config.public_host,
            "uptime_secs": crate::miniserver::heartbeat_uptime_secs(),
            "admin_port": settings.port,
            "login": settings.password.is_some(),
        },
        "miniserver": {
            "paired": ours.is_some(),
            "serial": ours.as_ref().map(|c| c.master.clone()),
            "last_config": last_config.map(unix_secs),
        },
        "bindings": bindings,
        "music": {
            "qobuz_enabled": !file.audioserver.qobuz_disabled,
            "tunein_enabled": !file.audioserver.tunein_disabled,
            "qobuz_browse_speaker": file.audioserver.qobuz_browse_speaker,
        },
        "diagnosis": diagnosis,
    })
}

async fn status(State(state): State<AdminState>) -> Response {
    match diagnosis(&state).await {
        Some(report) => Json(status_json(&state, report)).into_response(),
        None => unavailable(),
    }
}

async fn set_zone(
    State(state): State<AdminState>,
    UrlPath(player_id): UrlPath<usize>,
    Json(binding): Json<ZoneBinding>,
) -> Response {
    let (reply, rx) = oneshot::channel();
    let command = IoCommand::SetZoneBinding {
        player_id,
        binding,
        reply,
    };
    if state.from_api.send(command).await.is_err() {
        return unavailable();
    }
    match rx.await {
        Ok(Ok(report)) => Json(status_json(
            &state,
            serde_json::to_value(report).unwrap_or(Value::Null),
        ))
        .into_response(),
        Ok(Err(message)) => (StatusCode::BAD_REQUEST, message).into_response(),
        Err(_) => unavailable(),
    }
}

/// `PUT api/music`: `{qobuz_enabled, tunein_enabled, qobuz_browse_speaker}`; absent fields
/// stay as they are, an empty `qobuz_browse_speaker` means automatic.
async fn set_music(
    State(state): State<AdminState>,
    Json(settings): Json<crate::coordinator::MusicSettings>,
) -> Response {
    let (reply, rx) = oneshot::channel();
    let command = IoCommand::SetMusicSettings { settings, reply };
    if state.from_api.send(command).await.is_err() {
        return unavailable();
    }
    match rx.await {
        Ok(Ok(report)) => Json(status_json(
            &state,
            serde_json::to_value(report).unwrap_or(Value::Null),
        ))
        .into_response(),
        Ok(Err(message)) => (StatusCode::BAD_REQUEST, message).into_response(),
        Err(_) => unavailable(),
    }
}

async fn rescan(State(state): State<AdminState>) -> Response {
    let browse = Duration::from_secs(3);
    let (speakers, ()) = tokio::join!(
        crate::speaker::discovery::browse_speakers(browse),
        crate::cast::warm_known_cast_devices(browse)
    );
    let speakers = speakers.unwrap_or_else(|e| {
        warn!(api = "admin", error = %e, "speaker search failed");
        Vec::new()
    });
    let (reply, rx) = oneshot::channel();
    if state
        .from_api
        .send(IoCommand::SpeakersFound { speakers, reply })
        .await
        .is_err()
    {
        return unavailable();
    }
    match rx.await {
        Ok(report) => Json(status_json(
            &state,
            serde_json::to_value(report).unwrap_or(Value::Null),
        ))
        .into_response(),
        Err(_) => unavailable(),
    }
}

async fn network(State(state): State<AdminState>) -> Json<Value> {
    let settings = &state.settings;
    Json(json!({
        "interface": network::gather(),
        "public_host": state.app_config.public_host,
        "ports": {
            "remote": crate::net_util::REMOTE_HTTP_PORT,
            "miniserver": 7095,
            "discovery_udp": crate::discovery::DISCOVERY_LISTEN_PORT,
            "admin": settings.port,
        },
    }))
}

// ---------- actions ----------

async fn update_check(State(state): State<AdminState>) -> Response {
    match check_for_update(&state.http).await {
        Ok(result) => Json(result).into_response(),
        Err(e) => {
            warn!(api = "admin", error = %e, "update check failed");
            (StatusCode::BAD_GATEWAY, format!("update check failed: {e}")).into_response()
        }
    }
}

/// Compare the build's commit with `main` on GitHub.
async fn check_for_update(http: &reqwest::Client) -> anyhow::Result<Value> {
    let get = |url: String| async move {
        let response = http.get(url).send().await?.error_for_status()?;
        anyhow::Ok(response.json::<Value>().await?)
    };
    let latest = get(format!("https://api.github.com/repos/{REPO}/commits/main")).await?;
    let latest_sha = latest["sha"].as_str().unwrap_or_default().to_string();
    let latest_date = latest["commit"]["committer"]["date"].clone();
    let Some(built) = git_sha() else {
        return Ok(json!({
            "state": "unknown",
            "latest_sha": latest_sha,
            "latest_date": latest_date,
        }));
    };
    let compare = get(format!(
        "https://api.github.com/repos/{REPO}/compare/{built}...main"
    ))
    .await?;
    Ok(update_state(built, &latest_sha, latest_date, &compare))
}

/// `up_to_date`, `available` (main has newer commits) or `unknown` (a local build).
fn update_state(built: &str, latest_sha: &str, latest_date: Value, compare: &Value) -> Value {
    let state = match compare["status"].as_str() {
        Some("identical") => "up_to_date",
        Some("ahead") => "available",
        _ => "unknown",
    };
    json!({
        "state": state,
        "built_sha": built,
        "latest_sha": latest_sha,
        "latest_date": latest_date,
        "commits_behind": compare["ahead_by"].as_u64().unwrap_or(0),
    })
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    download: Option<String>,
}

async fn logs_text(Query(query): Query<LogQuery>) -> Response {
    let mut response = logs::text().into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if query.download.is_some() {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"loxone-audioserver.log\""),
        );
    }
    response
}

#[derive(Deserialize)]
struct Confirm {
    #[serde(default)]
    confirm: bool,
}

fn not_confirmed() -> Response {
    (StatusCode::BAD_REQUEST, "confirmation missing").into_response()
}

async fn restart(Json(body): Json<Confirm>) -> Response {
    if !body.confirm {
        return not_confirmed();
    }
    info!(api = "admin", "restart requested");
    request_restart();
    Json(json!({"restarting": true})).into_response()
}

async fn unpair(State(state): State<AdminState>, Json(body): Json<Confirm>) -> Response {
    if !body.confirm {
        return not_confirmed();
    }
    match forget_miniserver(&state, false).await {
        Ok(()) => Json(json!({"restarting": true})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn factory_reset(State(state): State<AdminState>, Json(body): Json<Confirm>) -> Response {
    if !body.confirm {
        return not_confirmed();
    }
    match forget_miniserver(&state, true).await {
        Ok(()) => Json(json!({"restarting": true})).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// Unpair: drop the Miniserver's configuration and set the pairing key aside, so the
/// Miniserver has to pair again; then restart, which makes a new key. A factory reset also
/// drops the zone settings. Both keep a copy of what they remove.
async fn forget_miniserver(state: &AdminState, factory: bool) -> anyhow::Result<()> {
    let stamp = unix_secs(SystemTime::now());
    reset_files(
        &AudioserverConfigFile::path(),
        &crate::app_config::private_key_path(),
        stamp,
        factory,
    )?;
    let _ = state
        .from_api
        .send(IoCommand::LoxoneSetConfig {
            raw: b"[]".to_vec(),
            parsed: [HashMap::new()],
        })
        .await;
    warn!(
        api = "admin",
        factory, "audioserver unpaired from the admin page; restarting"
    );
    request_restart();
    Ok(())
}

/// The file side of unpair / factory reset (separate for tests).
fn reset_files(config: &Path, key: &Path, stamp: u64, factory: bool) -> anyhow::Result<()> {
    // The backup must hold the latest changes, not the last flush.
    AudioserverConfigFile::flush();
    if factory && config.exists() {
        std::fs::copy(config, backup_path(config, stamp))?;
    }
    AudioserverConfigFile::update_keeping(
        if factory {
            Keep::Nothing
        } else {
            Keep::Mappings
        },
        |file| {
            file.clear_loxone();
            if factory {
                file.audioserver = ZoneConfig::default();
            }
            Ok(())
        },
    )?;
    if key.exists() {
        std::fs::rename(key, backup_path(key, stamp))?;
    }
    Ok(())
}

fn backup_path(path: &Path, stamp: u64) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".bak-{stamp}"));
    PathBuf::from(name)
}

#[cfg(test)]
mod tests;
