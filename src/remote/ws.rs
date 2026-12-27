//! 7091 Axum HTTP server and WebSocket session loop.

use std::time::Duration;

use anyhow::Context;
use axum::{
    body::{Body, Bytes},
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, Path, Query, State,
    },
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get, put},
    Router,
};
use reqwest::Client;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;
use tokio::{
    net::TcpListener,
    sync::{broadcast, mpsc},
};
use tower_http::cors::{Any, CorsLayer};
use tracing::{debug, error, info, warn};

use crate::connect_bootstrap::{resync_connect_audio_events, ConnectSurface};
use crate::radio::{CustomRadioError, CustomRadioStore};
use crate::upnp::stream::RelayProfile;
use crate::voice_upload;
use crate::AppConfig;

use super::{Api, AppState, IoCommand, IoEvent};

pub async fn start(
    app_config: AppConfig,
    from_api: mpsc::Sender<IoCommand>,
    from_roon: broadcast::Sender<IoEvent>,
) {
    if let Err(error) = serve(app_config, from_api, from_roon).await {
        error!(port = 7091, api = "remote", error = %error, "remote api stopped");
    }
}

async fn serve(
    app_config: AppConfig,
    from_api: mpsc::Sender<IoCommand>,
    from_roon: broadcast::Sender<IoEvent>,
) -> anyhow::Result<()> {
    debug!(port = 7091, api = "remote", "remote api listening");

    let cors = CorsLayer::new()
        .allow_methods([Method::GET, Method::PUT, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::ACCEPT])
        .allow_origin(Any);

    let admin = crate::admin::router(app_config.clone(), from_api.clone());
    let tls_names = vec![app_config.hostname.clone(), app_config.public_host.clone()];
    let app_state = AppState {
        app_config,
        client: relay_client()?,
        from_roon: from_roon.clone(),
        from_api,
    };

    let app = Router::new()
        .route("/", any(ws_handler))
        .merge(relay_routes())
        .route(
            "/audio/cfg/radios/coverurl/{id}",
            get(radio_cover_get).put(radio_cover_put),
        )
        .route(
            "/audio/cfg/upload/audioupload/add/{file}",
            put(voice_upload_put).layer(DefaultBodyLimit::max(voice_upload::MAX_UPLOAD_BYTES)),
        )
        .route(
            &format!("{}/{{file}}", voice_upload::SERVE_PREFIX),
            get(voice_upload_get),
        )
        .fallback(unmatched_http)
        .layer(cors)
        .with_state(app_state)
        // After the CORS layer: other sites must not call the admin API from a browser.
        .nest("/admin", admin)
        // The nested page answers on `/admin` only.
        .route(
            "/admin/",
            get(|| async { axum::response::Redirect::permanent("/admin") }),
        );

    let tcp = TcpListener::bind("0.0.0.0:7091")
        .await
        .context("bind 0.0.0.0:7091")?;
    // TLS for the Miniserver's relay of remote sessions, plain `ws://` for LAN clients.
    let acceptor = crate::tls::self_signed_acceptor(tls_names)?;
    let listener = crate::tls::DualListener::new(tcp, acceptor).context("7091 listener")?;

    axum::serve(listener, app)
        .await
        .context("axum serve 7091")?;

    Ok(())
}

/// Largest 7091 message: App commands are short paths (uploads are HTTP).
const MAX_MESSAGE_BYTES: usize = 1 << 20;

#[axum::debug_handler]
async fn ws_handler(ws: WebSocketUpgrade, State(app_state): State<AppState>) -> Response {
    ws.protocols(["remotecontrol"])
        .accept_unmasked_frames(true)
        .max_message_size(MAX_MESSAGE_BYTES)
        .on_upgrade(|socket| handle_socket(socket, app_state))
}

/// The relay routes: covers (`/cors-proxy`) and speaker streams ([`STREAM_RELAY_PATH`]). Each
/// URL carries the signature the audioserver gave it ([`crate::proxy_sign`]).
fn relay_routes() -> Router<AppState> {
    Router::new()
        .route("/cors-proxy", get(cors_proxy_handler))
        // The same relay where the 17.x App also finds it: through the Miniserver
        // (`/proxy/{uuid}/imgcache/…` arrives here over TLS without its prefix), and on the
        // LAN, where the App's retry asks its own connection (this port) with the prefix.
        .route(
            crate::zone_enrich::IMGCACHE_RELAY_PATH,
            get(cors_proxy_handler),
        )
        .route(IMGCACHE_PROXIED_PATH, get(cors_proxy_handler))
        .route(
            &format!("{STREAM_RELAY_PATH}/{{sig}}"),
            get(stream_relay_handler),
        )
        .route(
            &format!("{STREAM_RELAY_PATH}/{{profile}}/{{sig}}"),
            get(stream_relay_profile_handler),
        )
}

#[derive(serde::Deserialize)]
struct CorsProxyQuery {
    url: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    sig: String,
}

fn is_allowed_proxy_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with("http://") || trimmed.starts_with("https://")
}

fn cors_error_response(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .body(Body::empty())
        .unwrap()
        .into_response()
}

/// The image type a cover's first bytes show (PNG, JPEG, GIF, WebP).
fn image_type_of(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF8") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn guess_image_content_type(url: &str) -> Option<&'static str> {
    let lower = url.to_lowercase();
    if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else if lower.contains("qobuz.com") || lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else {
        None
    }
}

/// Upstream URL for the cors-proxy: `url` with `_=<cache_bust>` appended to its query.
/// Stores a voice recording the App uploads before `audio/grouped/playuploadedfile/...`.
/// `Path` has already percent-decoded `file`; the play command decodes its name the same way.
async fn voice_upload_put(Path(file): Path<String>, body: Bytes) -> StatusCode {
    let dir = std::path::Path::new(voice_upload::UPLOAD_DIR);
    match voice_upload::store(dir, &file, &body).await {
        Ok(path) => {
            info!(
                port = 7091,
                api = "remote",
                file = %path.display(),
                bytes = body.len(),
                "remote api voice upload stored"
            );
            StatusCode::OK
        }
        Err(error) => {
            warn!(port = 7091, api = "remote", file = %file, error = %error, "remote api voice upload rejected");
            StatusCode::BAD_REQUEST
        }
    }
}

/// Serves a stored voice recording to the Cast device that plays it.
async fn voice_upload_get(Path(file): Path<String>) -> Response {
    let dir = std::path::Path::new(voice_upload::UPLOAD_DIR);
    match voice_upload::read(dir, &file).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "audio/wav")], bytes).into_response(),
        Err(error) => {
            debug!(port = 7091, api = "remote", file = %file, error = %error, "voice upload not served");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// Logs HTTP requests no 7091 route handles (at debug: browsers and LAN scanners hit this) and
/// answers 404, so an unsupported App upload can be found with `RUST_LOG=…=debug`.
async fn unmatched_http(method: Method, uri: Uri, headers: HeaderMap) -> StatusCode {
    let header_str = |name: header::HeaderName| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    debug!(
        port = 7091,
        api = "remote",
        method = %method,
        path = %uri.path(),
        has_query = uri.query().is_some(),
        content_type = %header_str(header::CONTENT_TYPE),
        content_length = %header_str(header::CONTENT_LENGTH),
        "remote api unhandled http request"
    );
    StatusCode::NOT_FOUND
}

/// How long the relay waits to connect to a station or cover host.
const RELAY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// `url` without its query or fragment, for logs: stream and CDN URLs can carry tokens there,
/// and the admin page shows the log.
fn loggable_url(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

fn proxy_fetch_url(url: &str, cache_bust: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}_={}", urlencoding::encode(cache_bust))
}

/// Path of the audio stream relay: `?url=<encoded>` only. A KEF LSX drops what follows a `&`
/// in the URL it is given, so `cors-proxy?url=…&id=stream` reached us without the `id`
/// (2026-12-05).
pub const STREAM_RELAY_PATH: &str = "/cors-proxy/stream";

#[derive(Debug, serde::Deserialize)]
struct StreamRelayQuery {
    url: String,
}

#[axum::debug_handler]
async fn cors_proxy_handler(
    Query(query): Query<CorsProxyQuery>,
    State(app_state): State<AppState>,
) -> Response {
    let stream = (query.id == crate::upnp::stream::STREAM_RELAY_ID).then_some(RelayProfile::Plain);
    relay(query.url, query.id, &query.sig, stream, &app_state.client).await
}

/// The `imgcache` path as the App's cover retry asks it with its `/proxy/{uuid}` prefix.
const IMGCACHE_PROXIED_PATH: &str = "/proxy/{via}/imgcache/cors-proxy";

/// The HTTP client the relay fetches with. No overall timeout: a relayed radio stream runs
/// for hours.
fn relay_client() -> anyhow::Result<Client> {
    Client::builder()
        .connect_timeout(RELAY_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .context("build relay http client")
}

/// The cover relay on its own, for the admin page's port: the App loads a port-less cover URL
/// there first. Covers only, never a speaker stream.
pub(crate) fn cover_relay_routes() -> anyhow::Result<Router> {
    Ok(Router::new()
        .route(
            crate::zone_enrich::IMGCACHE_RELAY_PATH,
            get(cover_only_handler),
        )
        .route(IMGCACHE_PROXIED_PATH, get(cover_only_handler))
        .with_state(relay_client()?))
}

async fn cover_only_handler(
    Query(query): Query<CorsProxyQuery>,
    State(client): State<Client>,
) -> Response {
    if query.id == crate::upnp::stream::STREAM_RELAY_ID {
        return cors_error_response(StatusCode::NOT_FOUND);
    }
    relay(query.url, query.id, &query.sig, None, &client).await
}

/// An audio stream for a speaker: answered the Icecast way, Ogg FLAC repackaged as FLAC.
#[axum::debug_handler]
async fn stream_relay_handler(
    Path(sig): Path<String>,
    Query(query): Query<StreamRelayQuery>,
    State(app_state): State<AppState>,
) -> Response {
    let id = crate::upnp::stream::STREAM_RELAY_ID.to_string();
    relay(
        query.url,
        id,
        &sig,
        Some(RelayProfile::Plain),
        &app_state.client,
    )
    .await
}

/// An audio stream for a renderer that wants its own content types (`/cors-proxy/stream/beo`).
#[axum::debug_handler]
async fn stream_relay_profile_handler(
    Path((profile, sig)): Path<(String, String)>,
    Query(query): Query<StreamRelayQuery>,
    State(app_state): State<AppState>,
) -> Response {
    let Some(profile) = RelayProfile::from_segment(&profile) else {
        return cors_error_response(StatusCode::NOT_FOUND);
    };
    let id = crate::upnp::stream::STREAM_RELAY_ID.to_string();
    relay(query.url, id, &sig, Some(profile), &app_state.client).await
}

/// Relay `url` when `sig` is its signature; `stream`: an audio stream for a speaker, answered
/// with that profile's types.
async fn relay(
    url: String,
    id: String,
    sig: &str,
    stream: Option<RelayProfile>,
    client: &Client,
) -> Response {
    if url.is_empty() || !is_allowed_proxy_url(&url) {
        return cors_error_response(StatusCode::BAD_REQUEST);
    }
    if !crate::proxy_sign::verify(&url, sig) {
        debug!(
            port = 7091,
            api = "remote",
            "cors-proxy refused an unsigned url"
        );
        return cors_error_response(StatusCode::FORBIDDEN);
    }
    let query = CorsProxyQuery {
        url,
        id,
        sig: String::new(),
    };
    let cache_bust = if query.id.is_empty() {
        "x".to_string()
    } else {
        query.id
    };
    let fetch_url = proxy_fetch_url(&query.url, &cache_bust);
    let logged = loggable_url(&query.url);
    debug!(port = 7091, api = "remote", url = %logged, "cors-proxy fetch");
    let mut request = client.get(&fetch_url);
    if stream.is_some() {
        // A custom station's stream behind a login: we log in, the speaker does not.
        request = crate::radio::with_stream_credentials(request, &query.url).await;
    }
    let mut reqwest_response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            warn!(port = 7091, api = "remote", url = %logged, error = %error.without_url(), "cors-proxy request failed");
            return cors_error_response(StatusCode::BAD_GATEWAY);
        }
    };
    let status = reqwest_response.status();
    if !status.is_success() {
        warn!(port = 7091, api = "remote", %status, url = %logged, "cors-proxy upstream non-success");
    }
    // A relayed audio stream's first bytes say whether it is Ogg FLAC, which is repackaged as
    // plain FLAC (a KEF LSX plays only that).
    let mut head = Vec::new();
    // A cover the upstream does not label as an image (Focal-Naim's station logos come as
    // `binary/octet-stream`) is labelled from its first bytes: under `nosniff` the App would
    // not show it.
    let unlabelled_cover = stream.is_none()
        && status.is_success()
        && !reqwest_response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.trim_start().to_ascii_lowercase().starts_with("image/"));
    let probe = if stream.is_some() && status.is_success() {
        STREAM_PROBE_BYTES
    } else if unlabelled_cover {
        IMAGE_PROBE_BYTES
    } else {
        0
    };
    if probe > 0 {
        while head.len() < probe {
            match reqwest_response.chunk().await {
                Ok(Some(chunk)) => head.extend_from_slice(&chunk),
                Ok(None) => break,
                Err(error) => {
                    warn!(port = 7091, api = "remote", url = %logged, error = %error.without_url(), "cors-proxy stream read failed");
                    break;
                }
            }
        }
    }
    let ogg_flac = stream.is_some() && crate::ogg_flac::is_ogg_flac(&head);
    let mut response_builder = Response::builder().status(status);
    if let Some(headers) = response_builder.headers_mut() {
        *headers = reqwest_response.headers().clone();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
        // Upstream content is shown on this origin (where /admin also lives): never as a
        // page that runs script, and never with the upstream's cookies.
        headers.remove(header::SET_COOKIE);
        headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
        headers.insert(header::CONTENT_SECURITY_POLICY, "sandbox".parse().unwrap());
        if unlabelled_cover {
            if let Some(ct) = image_type_of(&head).or_else(|| guess_image_content_type(&query.url))
            {
                headers.insert(header::CONTENT_TYPE, ct.parse().unwrap());
            }
        }
        if ogg_flac {
            headers.insert(header::CONTENT_TYPE, "audio/flac".parse().unwrap());
            // The repackaged body is shorter than the upstream's.
            headers.remove(header::CONTENT_LENGTH);
        }
        if let Some(profile) = stream {
            let upstream = headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            if let Ok(value) = profile.content_type(upstream).parse() {
                headers.insert(header::CONTENT_TYPE, value);
            }
        }
    }
    let body = {
        use futures_util::StreamExt;
        let upstream = futures_util::stream::once(async move { Ok(Bytes::from(head)) })
            .chain(reqwest_response.bytes_stream());
        if ogg_flac {
            debug!(port = 7091, api = "remote", url = %logged, "cors-proxy repackaging ogg flac as flac");
            let mut converter = crate::ogg_flac::OggFlacToFlac::new();
            Body::from_stream(upstream.map(move |chunk: Result<Bytes, reqwest::Error>| {
                chunk.map(|bytes| Bytes::from(converter.push(&bytes)))
            }))
        } else {
            Body::from_stream(upstream)
        }
    };
    let mut response = response_builder.body(body).unwrap().into_response();
    if stream.is_some() {
        relay_as_stream(&mut response);
    }
    response
}

/// Bytes of a relayed stream read before answering, to recognise Ogg FLAC (its first page is
/// under 100 bytes).
const STREAM_PROBE_BYTES: usize = 512;
/// Enough of a cover for [`image_type_of`].
const IMAGE_PROBE_BYTES: usize = 12;

/// Answer a relayed audio stream the way Icecast does: HTTP/1.0, no length, the body ends when
/// the connection closes. hyper otherwise sends a body of unknown length chunked, and a KEF LSX
/// refuses a FLAC stream sent chunked (MP3 it plays). The upstream's own hop-by-hop headers
/// are not forwarded: a `transfer-encoding` would bring the chunking back.
fn relay_as_stream(response: &mut Response) {
    *response.version_mut() = axum::http::Version::HTTP_10;
    let headers = response.headers_mut();
    for name in [
        header::TRANSFER_ENCODING,
        header::CONNECTION,
        header::TE,
        header::TRAILER,
    ] {
        headers.remove(name);
    }
    headers.remove("keep-alive");
    headers.insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );
}

#[axum::debug_handler]
async fn radio_cover_put(
    Path(id): Path<String>,
    State(app_state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let id = urlencoding::decode(&id)
        .map(|s| s.into_owned())
        .unwrap_or(id);
    if body.is_empty() {
        return radio_cover_error(
            StatusCode::BAD_REQUEST,
            CustomRadioError::MissingPayload,
            "empty cover payload",
        );
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg");
    let store = CustomRadioStore::new(None);
    match store
        .set_cover(
            &id,
            &body,
            content_type,
            &app_state.app_config.cover_proxy_base(),
        )
        .await
    {
        Ok(Some(_)) => {
            let _ = app_state.from_roon.send(IoEvent::CustomUrlChanged);
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                json!({}).to_string(),
            )
                .into_response()
        }
        Ok(None) => radio_cover_error(
            StatusCode::NOT_FOUND,
            CustomRadioError::FileNotFound,
            "station not found",
        ),
        Err(error) => {
            warn!(port = 7091, api = "remote", station_id = %id, error = %error, "custom radio cover upload failed");
            radio_cover_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                CustomRadioError::FileCreationFailed,
                &error.to_string(),
            )
        }
    }
}

#[axum::debug_handler]
async fn radio_cover_get(Path(id): Path<String>, State(_app_state): State<AppState>) -> Response {
    let id = urlencoding::decode(&id)
        .map(|s| s.into_owned())
        .unwrap_or(id);
    let store = CustomRadioStore::new(None);
    match store.read_cover(&id).await {
        Ok(Some((bytes, content_type))) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, content_type)],
            bytes,
        )
            .into_response(),
        Ok(None) => radio_cover_error(
            StatusCode::NOT_FOUND,
            CustomRadioError::FileNotFound,
            "cover not found",
        ),
        Err(error) => {
            warn!(port = 7091, api = "remote", station_id = %id, error = %error, "custom radio cover read failed");
            radio_cover_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                CustomRadioError::Other,
                &error.to_string(),
            )
        }
    }
}

fn radio_cover_error(status: StatusCode, error: CustomRadioError, error_info: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({
            "error": error.code(),
            "errorInfo": error_info,
        })
        .to_string(),
    )
        .into_response()
}

/// Push live zone state to a new 7091 connection (authoritative registry via Status).
async fn push_initial_audio_events(
    socket: &mut WebSocket,
    app_config: &AppConfig,
    from_api: mpsc::Sender<IoCommand>,
) {
    use crate::connect_bootstrap::{fetch_connect_player_states, ConnectSurface};
    use crate::zone_registry::encode_audio_event_payload;

    let states =
        fetch_connect_player_states(&from_api, app_config, ConnectSurface::Remote7091).await;
    for state in states {
        let player_id = state.playerid.0;
        match encode_audio_event_payload(&state) {
            Ok(broadcast) => {
                if socket.send(Message::from(broadcast)).await.is_err() {
                    break;
                }
            }
            Err(e) => {
                warn!(port = 7091, api = "remote", player_id, error = %e, "failed to encode initial audio_event")
            }
        }
    }
}

/// How long a connection waits for `secure/authenticate` before it gets the zones' state anyway
/// (a client that never logs in).
const LOGIN_WAIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How long after `secure/authenticate` its answer may take: three requests to the Miniserver of
/// up to 5 s each. Only reached when the login was never answered.
const LOGIN_ANSWER_WAIT: Duration = Duration::from_secs(20);

/// Whether this is the App's login, whose answer the zones' state waits for.
fn is_login(command: &str) -> bool {
    command.trim_start().starts_with("secure/authenticate/")
}

fn is_login_answer(message: &Message) -> bool {
    matches!(message, Message::Text(text) if text.contains("\"authenticate_result\""))
}

/// Commands a 7091 connection may have waiting while one runs.
const COMMAND_QUEUE: usize = 64;

/// Aborts the task when dropped.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn handle_socket(mut socket: WebSocket, app_state: AppState) {
    let session_token = crate::app_config::new_session_token();
    let msg = Message::from(format!(
        "LWSS V {} | ~API:{}~ | Session-Token: {}",
        app_state.app_config.version, app_state.app_config.api_version, session_token,
    ));
    info!(
        port = 7091,
        api = "remote",
        session_token,
        "remote websocket connected"
    );
    if socket.send(msg).await.is_err() {
        info!(
            port = 7091,
            api = "remote",
            session_token,
            "remote websocket closed before greeting"
        );
        return;
    }

    let app_config = app_state.app_config.clone();
    let from_api = app_state.from_api.clone();
    let (async_outbound, mut async_outbound_rx) = mpsc::unbounded_channel();
    let api = Api::new(
        app_config.clone(),
        app_state.from_api,
        app_state.from_roon.clone(),
        async_outbound,
        session_token.clone(),
    );
    let mut receiver = app_state.from_roon.subscribe();
    let mut inbound_log_count: u32 = 0;

    // Commands run in order on their own task and answer through `async_outbound`, so a slow
    // one (a browse, a Cast call) does not stop this loop from forwarding events meanwhile.
    let (inbound, mut inbound_rx) = mpsc::channel::<axum::extract::ws::Utf8Bytes>(COMMAND_QUEUE);
    let worker_token = session_token.clone();
    // Stopped when this connection ends, so commands still queued are not run for nobody.
    let _worker = AbortOnDrop(tokio::spawn(async move {
        while let Some(text) = inbound_rx.recv().await {
            match api.process_message(text).await {
                Ok(message) => {
                    if api.async_outbound.send(message).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    error!(port = 7091, api = "remote", error = %error, session_token = worker_token, "remote command handler failed");
                }
            }
        }
    }));

    // The App works out a zone's tile from the first state it gets, and again only from one that
    // differs, and shows every tile idle until its login is answered. So no zone state goes out
    // before that answer: a playing zone would keep an idle tile until something about it changed.
    let mut snapshot_sent = false;
    let snapshot_due = tokio::time::sleep(LOGIN_WAIT);
    tokio::pin!(snapshot_due);

    loop {
        tokio::select! {
            Some(message) = async_outbound_rx.recv() => {
                let logged_in = !snapshot_sent && is_login_answer(&message);
                if socket.send(message).await.is_err() {
                    info!(port = 7091, api = "remote", session_token, "remote websocket send failed; closing");
                    return;
                }
                if logged_in {
                    snapshot_sent = true;
                    push_initial_audio_events(&mut socket, &app_config, from_api.clone()).await;
                }
            },
            () = &mut snapshot_due, if !snapshot_sent => {
                debug!(port = 7091, api = "remote", session_token, "no app login; sending zone states");
                snapshot_sent = true;
                push_initial_audio_events(&mut socket, &app_config, from_api.clone()).await;
            },
            option = socket.recv() => {
                if let Some(result) = option {
                    if let Ok(message) = result {
                        match message {
                            Message::Text(utf8_bytes) => {
                                inbound_log_count += 1;
                                crate::command_audit::log_inbound(
                                    crate::command_audit::PORT_REMOTE,
                                    &session_token,
                                    utf8_bytes.trim(),
                                );
                                if !snapshot_sent && is_login(&utf8_bytes) {
                                    snapshot_due
                                        .as_mut()
                                        .reset(tokio::time::Instant::now() + LOGIN_ANSWER_WAIT);
                                }
                                // Never waits: a full queue drops the command rather than stop
                                // this loop from forwarding events and answering pings.
                                match inbound.try_send(utf8_bytes) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(text)) => {
                                        warn!(port = 7091, api = "remote", session_token, bytes = text.len(), "remote command queue full; command dropped");
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => return,
                                }
                            },
                            Message::Close(close_frame) => {
                                info!(
                                    port = 7091,
                                    api = "remote",
                                    ?close_frame,
                                    session_token,
                                    commands = inbound_log_count,
                                    "remote websocket closed by client"
                                );
                                return;
                            },
                            _ => ()
                        }
                    } else {
                        info!(
                            port = 7091,
                            api = "remote",
                            session_token,
                            commands = inbound_log_count,
                            "remote connection dropped by client"
                        );
                        return;
                    }
                } else {
                    info!(
                        port = 7091,
                        api = "remote",
                        session_token,
                        commands = inbound_log_count,
                        "remote connection closed by client"
                    );
                    return;
                }
            },
            result = receiver.recv() => {
                match result {
                    Ok(io_event) => match io_event {
                        // The snapshot will carry it.
                        IoEvent::State(_) if !snapshot_sent => {}
                        IoEvent::State(event) => {
                            if socket.send(Message::Text(event.wire())).await.is_err() {
                                info!(port = 7091, api = "remote", session_token, "remote websocket send failed; closing");
                                return;
                            }
                        },
                        IoEvent::ConfigUpdated(_) => {}
                        // Reference: hw_event heartbeats on 7095 (Miniserver) only, not 7091 Web UI.
                        IoEvent::HardwareState(_) => {}
                        IoEvent::CustomUrlChanged => {
                            let broadcast = format_customurl_changed_event();
                            if socket.send(Message::from(broadcast)).await.is_err() {
                                return;
                            }
                        }
                        IoEvent::ServicesChanged { added } => {
                            for event in format_services_changed_events(added) {
                                if socket.send(Message::from(event)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        IoEvent::RoomFavChanged { playerid, count } => {
                            let broadcast = format_roomfav_changed_event(playerid, count);
                            if socket.send(Message::from(broadcast)).await.is_err() {
                                return;
                            }
                        }
                        IoEvent::QueueChanged { playerid, size } => {
                            let broadcast = format_queue_changed_event(playerid, size);
                            if socket.send(Message::from(broadcast)).await.is_err() {
                                return;
                            }
                        }
                    },
                    Err(RecvError::Lagged(_)) if !snapshot_sent => {}
                    Err(RecvError::Lagged(skipped)) => {
                        warn!(
                            skipped,
                            port = crate::command_audit::PORT_REMOTE,
                            "state broadcast lagged; resyncing from registry via Status"
                        );
                        let payloads = resync_connect_audio_events(
                            &from_api,
                            &app_config,
                            ConnectSurface::Remote7091,
                        )
                        .await;
                        for broadcast in payloads {
                            if socket.send(Message::from(broadcast)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        warn!(port = 7091, api = "remote", error = %error, session_token, "remote event receiver failed");
                    },
                }
                // {"audio_sync_event":[{"group":"fe78dcce-e931-095d-0eff-018e010d95d8","mastervolume":25,"players":[{"id":"${zone[15].player.uuid}","playerid":${zone[15].player.playerid}},{"id":"${zone[14].player.uuid}","playerid":${zone[14].player.playerid}}],"type":"dynamic"}]}
            }
        }
    }
}

/// Loxone `customurl_changed_event` — custom radio browse reload (must be `[]`, not `{}`).
pub fn format_customurl_changed_event() -> String {
    r#"{"customurl_changed_event":[]}"#.to_string()
}

/// What makes the Loxone App reload its music services after Qobuz is switched on or off:
/// `reloadmusicapp_event` with cause `spotify` (the App then raises `ServiceChanged`; any other
/// cause asks the user to reload the App), then `service_changed_event`. As the earlier Qobuz
/// Connect build sent on account add / delete.
pub fn format_services_changed_events(added: bool) -> [String; 2] {
    let action = if added { "useradd" } else { "userdel" };
    [
        serde_json::json!({
            "reloadmusicapp_event": [{
                "action": action, "cause": "spotify", "reload": 1,
                "user": crate::qobuz::SERVICE_USER,
            }]
        })
        .to_string(),
        r#"{"service_changed_event":[{"action":"serviceschanged"}]}"#.to_string(),
    ]
}

/// `audio_queue_event`: the V2 queue panel refetches `getqueue` on `playerId`, the legacy
/// `QueueLoader` on `playerid`. `restrictions` `1`: the App cannot edit the queue.
pub fn format_queue_changed_event(playerid: usize, size: usize) -> String {
    serde_json::json!({
        "audio_queue_event": [{
            "playerid": playerid,
            "playerId": playerid,
            "queuesize": size,
            "restrictions": 1,
        }]
    })
    .to_string()
}

/// Loxone `roomfavchanged_event` — room favorites list changed for a zone.
pub fn format_roomfav_changed_event(playerid: usize, count: usize) -> String {
    serde_json::json!({
        "roomfavchanged_event": [{ "playerid": playerid, "count": count }]
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        proxy_fetch_url, relay_as_stream, relay_routes, unmatched_http, AppConfig, AppState, Client,
    };
    use crate::upnp::stream::{relay_url, RelayProfile};
    use axum::http::{HeaderMap, Method, StatusCode, Uri};

    /// The App shows a playing zone's tile only from a state that arrives after its login is
    /// answered, so none may go out before; a client that never logs in gets it after a wait.
    #[tokio::test]
    async fn zone_states_wait_for_the_login() {
        use super::{IoCommand, IoEvent, LOGIN_WAIT};
        use crate::config::{zone::PlayerMapping, zone::ZoneConfigBody, AudioserverConfigFile};
        use crate::player_state::{PlayerState, Playerid};
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        fn zone(playerid: Playerid, title: &str) -> PlayerState {
            PlayerState {
                playerid,
                title: title.into(),
                ..Default::default()
            }
        }

        let _config = AudioserverConfigFile::lock_for_test();
        AudioserverConfigFile::reset_cache_for_test(AudioserverConfigFile {
            audioserver: ZoneConfigBody {
                players: vec![PlayerMapping {
                    player_id: 1,
                    name: "Living".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let (from_roon, _) = tokio::sync::broadcast::channel(16);
        let (from_api, mut commands) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            while let Some(command) = commands.recv().await {
                if let IoCommand::Statuses(ids, reply) = command {
                    let _ = reply.send(ids.into_iter().map(|id| zone(id, "Snapshot")).collect());
                }
            }
        });
        let state = AppState {
            app_config: AppConfig::new("504F94000002".into(), None, None, None).unwrap(),
            client: Client::new(),
            from_roon: from_roon.clone(),
            from_api,
        };
        let app = axum::Router::new()
            .route("/", axum::routing::any(super::ws_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let (mut app, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let next = |message: Option<Result<Message, _>>| {
            let message: Result<Message, tokio_tungstenite::tungstenite::Error> =
                message.expect("open");
            message.unwrap().into_text().unwrap().to_string()
        };
        assert!(next(app.next().await).starts_with("LWSS V"));
        // A command is answered, so the connection is listening to events by now.
        app.send(Message::from("audio/cfg/mac")).await.unwrap();
        assert!(next(app.next().await).contains("mac_result"));
        let _ = from_roon.send(IoEvent::State(zone(Playerid(1), "Too early").into()));
        app.send(Message::from(
            "secure/authenticate/admin/bm90LXJzYQ%3D%3D/bm90LWFlcw%3D%3D",
        ))
        .await
        .unwrap();
        assert!(next(app.next().await).contains("authenticate_result"));
        assert!(next(app.next().await).contains("Snapshot"));
        let _ = from_roon.send(IoEvent::State(zone(Playerid(1), "Later").into()));
        assert!(next(app.next().await).contains("Later"));

        let connected = std::time::Instant::now();
        let (mut silent, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        assert!(next(silent.next().await).starts_with("LWSS V"));
        assert!(next(silent.next().await).contains("Snapshot"));
        assert!(connected.elapsed() >= LOGIN_WAIT);
    }

    /// What the speaker receives: a relayed stream is answered HTTP/1.0 without chunking and
    /// ends when the connection closes; anything else keeps hyper's chunked HTTP/1.1.
    #[tokio::test]
    async fn the_relay_repackages_ogg_flac_as_flac() {
        use axum::{routing::get, Router};
        let (ogg, flac) = crate::ogg_flac::sample_stream();
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let station = format!("http://{}/flac", upstream.local_addr().unwrap());
        tokio::spawn(async move {
            let route = Router::new().route(
                "/flac",
                get(move || {
                    let ogg = ogg.clone();
                    async move { ([("content-type", "application/ogg")], ogg) }
                }),
            );
            axum::serve(upstream, route).await.unwrap()
        });
        let (from_roon, _) = tokio::sync::broadcast::channel(4);
        let (from_api, _rx) = tokio::sync::mpsc::channel(4);
        let state = AppState {
            app_config: AppConfig::new("504F94000002".into(), None, None, None).unwrap(),
            client: Client::new(),
            from_roon,
            from_api,
        };
        let app = relay_routes().with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{addr}");

        // What the LSX is given: the stream path, `url` only (it drops what follows a '&').
        let relayed = reqwest::get(relay_url(&base, RelayProfile::Plain, &station))
            .await
            .unwrap();
        assert_eq!(relayed.version(), reqwest::Version::HTTP_10);
        assert_eq!(relayed.headers()["content-type"], "audio/flac");
        assert_eq!(relayed.bytes().await.unwrap().to_vec(), flac);

        // The Beoplay M3's names for the same stream; an unknown profile is not found.
        let beo = reqwest::get(relay_url(&base, RelayProfile::Beo, &station))
            .await
            .unwrap();
        assert_eq!(beo.headers()["content-type"], "audio/x-flac");
        assert_eq!(beo.bytes().await.unwrap().to_vec(), flac);
        let unknown = reqwest::get(format!(
            "http://{addr}{}/x/{}?url={}",
            super::STREAM_RELAY_PATH,
            crate::proxy_sign::sign(&station),
            urlencoding::encode(&station)
        ))
        .await
        .unwrap();
        assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);

        // Not an audio stream relay (a cover): passed on as it is.
        let cover = crate::zone_enrich::proxied_cover_url(&base, &station, "cover");
        let plain = reqwest::get(cover).await.unwrap();
        assert_eq!(plain.headers()["content-type"], "application/ogg");
        assert_eq!(plain.headers()["x-content-type-options"], "nosniff");
        assert_eq!(plain.headers()["content-security-policy"], "sandbox");
        assert!(plain.bytes().await.unwrap().starts_with(b"OggS"));
    }

    /// A cover served as `binary/octet-stream` (Focal-Naim's station logos) is labelled as the
    /// image it is, or the App does not show it under `nosniff`; a labelled one is kept.
    #[tokio::test]
    async fn the_relay_labels_a_cover_by_its_bytes() {
        use axum::{routing::get, Router};
        const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR-rest-of-image";
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", upstream.local_addr().unwrap());
        tokio::spawn(async move {
            let route = Router::new()
                .route(
                    "/logo",
                    get(|| async { ([("content-type", "binary/octet-stream")], PNG) }),
                )
                .route(
                    "/art",
                    get(|| async { ([("content-type", "image/jpeg")], &b"\xff\xd8\xff"[..]) }),
                );
            axum::serve(upstream, route).await.unwrap()
        });
        let (from_roon, _) = tokio::sync::broadcast::channel(4);
        let (from_api, _rx) = tokio::sync::mpsc::channel(4);
        let state = AppState {
            app_config: AppConfig::new("504F94000002".into(), None, None, None).unwrap(),
            client: Client::new(),
            from_roon,
            from_api,
        };
        let app = relay_routes().with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let logo = format!("{origin}/logo");
        let cover = reqwest::get(crate::zone_enrich::proxied_cover_url(&base, &logo, "x"))
            .await
            .unwrap();
        assert_eq!(cover.headers()["content-type"], "image/png");
        assert_eq!(cover.headers()["x-content-type-options"], "nosniff");
        assert_eq!(cover.bytes().await.unwrap().as_ref(), PNG);

        let art = format!("{origin}/art");
        let cover = reqwest::get(crate::zone_enrich::proxied_cover_url(&base, &art, "x"))
            .await
            .unwrap();
        assert_eq!(cover.headers()["content-type"], "image/jpeg");

        // The same cover on the `imgcache` path the App retries through the Miniserver (it
        // drops `viaproxy` there; a direct load keeps it).
        let relayed = crate::zone_enrich::proxied_cover_url(&base, &logo, "x")
            .replace("/cors-proxy?", "/imgcache/cors-proxy?");
        // On the LAN the App's retry keeps the `/proxy/{uuid}` prefix.
        let prefixed = relayed.replace("/imgcache/", "/proxy/some-uuid/imgcache/");
        for url in [
            relayed.clone(),
            format!("{relayed}&viaproxy=some-uuid"),
            prefixed,
        ] {
            let cover = reqwest::get(url).await.unwrap();
            assert_eq!(cover.status(), StatusCode::OK);
            assert_eq!(cover.headers()["access-control-allow-origin"], "*");
            assert_eq!(cover.bytes().await.unwrap().as_ref(), PNG);
        }
    }

    /// The admin port relays covers on both `imgcache` paths, signed only, and no speaker
    /// stream.
    #[tokio::test]
    async fn the_admin_port_relays_covers_only() {
        use axum::{routing::get, Router};
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", upstream.local_addr().unwrap());
        tokio::spawn(async move {
            let route = Router::new().route(
                "/art",
                get(|| async { ([("content-type", "image/jpeg")], &b"\xff\xd8\xff"[..]) }),
            );
            axum::serve(upstream, route).await.unwrap()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = super::cover_relay_routes().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let art = format!("{origin}/art");
        let sig = crate::proxy_sign::sign(&art);
        let query = format!("url={}&id=x&sig={sig}", urlencoding::encode(&art));
        for path in [
            "/imgcache/cors-proxy",
            "/proxy/some-uuid/imgcache/cors-proxy",
        ] {
            let cover = reqwest::get(format!("{base}{path}?{query}&viaproxy=u"))
                .await
                .unwrap();
            assert_eq!(cover.status(), StatusCode::OK, "{path}");
            assert_eq!(cover.headers()["access-control-allow-origin"], "*");
            assert_eq!(cover.bytes().await.unwrap().as_ref(), b"\xff\xd8\xff");
        }
        let unsigned = format!(
            "{base}/imgcache/cors-proxy?url={}&id=x",
            urlencoding::encode(&art)
        );
        assert_eq!(
            reqwest::get(unsigned).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let stream = format!(
            "{base}/imgcache/cors-proxy?url={}&id={}&sig={sig}",
            urlencoding::encode(&art),
            crate::upnp::stream::STREAM_RELAY_ID
        );
        assert_eq!(
            reqwest::get(stream).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        // The rest of 7091 is not here.
        let other = format!("{base}/cors-proxy?{query}");
        assert_eq!(
            reqwest::get(other).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }

    /// The relay fetches only URLs the audioserver signed: not another host, not the bare
    /// stream path, not a signature moved to another URL.
    #[tokio::test]
    async fn the_relay_refuses_unsigned_urls() {
        let (from_roon, _) = tokio::sync::broadcast::channel(4);
        let (from_api, _rx) = tokio::sync::mpsc::channel(4);
        let state = AppState {
            app_config: AppConfig::new("504F94000002".into(), None, None, None).unwrap(),
            client: Client::new(),
            from_roon,
            from_api,
        };
        let app = relay_routes().with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{addr}");
        let target = "http://127.0.0.1:80/api/status";
        let other = "https://example.org/a.jpg";
        let status = |url: String| async move { reqwest::get(url).await.unwrap().status() };

        let unsigned = format!("{base}/cors-proxy?url={}&id=x", urlencoding::encode(target));
        assert_eq!(status(unsigned).await, StatusCode::FORBIDDEN);
        let moved = format!(
            "{base}/cors-proxy?url={}&id=x&sig={}",
            urlencoding::encode(target),
            crate::proxy_sign::sign(other)
        );
        assert_eq!(status(moved).await, StatusCode::FORBIDDEN);
        let moved_stream = format!(
            "{base}{}/{}?url={}",
            super::STREAM_RELAY_PATH,
            crate::proxy_sign::sign(other),
            urlencoding::encode(target)
        );
        assert_eq!(status(moved_stream).await, StatusCode::FORBIDDEN);
        let bare = format!(
            "{base}{}?url={}",
            super::STREAM_RELAY_PATH,
            urlencoding::encode(target)
        );
        assert_eq!(status(bare).await, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_relayed_stream_is_sent_without_chunking() {
        use axum::{body::Body, response::Response, routing::get, Router};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Upstream station, read back through reqwest as the cors-proxy does.
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}/live", upstream.local_addr().unwrap());
        tokio::spawn(async move {
            let station = Router::new().route(
                "/live",
                get(|| async { ([("content-type", "audio/flac")], "fLaC-frames") }),
            );
            axum::serve(upstream, station).await.unwrap()
        });
        let relay = move |stream: bool| {
            let upstream_url = upstream_url.clone();
            async move {
                let upstream = reqwest::get(&upstream_url).await.unwrap();
                let mut response = Response::builder()
                    .header("content-type", "audio/flac")
                    .header("transfer-encoding", "chunked")
                    .body(Body::from_stream(upstream.bytes_stream()))
                    .unwrap();
                if stream {
                    relay_as_stream(&mut response);
                }
                response
            }
        };
        let (relay_stream, relay_cover) = (relay.clone(), relay);

        let app = Router::new()
            .route("/stream", get(move || relay_stream(true)))
            .route("/cover", get(move || relay_cover(false)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let fetch = |path: &'static str| async move {
            let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            socket
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut raw = Vec::new();
            // A close-delimited body ends with the connection; a chunked one does not.
            let _ = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                socket.read_to_end(&mut raw),
            )
            .await;
            String::from_utf8_lossy(&raw).to_lowercase()
        };
        let stream = fetch("/stream").await;
        assert!(stream.starts_with("http/1.0 200"), "{stream}");
        assert!(!stream.contains("transfer-encoding"), "{stream}");
        assert!(stream.contains("connection: close"));
        assert!(stream.ends_with("\r\n\r\nflac-frames"), "{stream}");

        let cover = fetch("/cover").await;
        assert!(cover.starts_with("http/1.1 200"), "{cover}");
        assert!(cover.contains("transfer-encoding: chunked"), "{cover}");
    }

    #[tokio::test]
    async fn unmatched_http_answers_not_found() {
        let status = unmatched_http(
            Method::PUT,
            Uri::from_static("/upload/audio_recording.wav"),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn logged_urls_drop_their_query() {
        assert_eq!(
            super::loggable_url("https://cdn.example/live.flac?token=secret&x=1"),
            "https://cdn.example/live.flac"
        );
        assert_eq!(super::loggable_url("http://h/a#frag"), "http://h/a");
        assert_eq!(super::loggable_url("http://h/a"), "http://h/a");
    }

    #[test]
    fn proxy_fetch_url_appends_the_cache_bust() {
        assert_eq!(
            proxy_fetch_url("https://media.focal-naim.com/s/2822.png", "x"),
            "https://media.focal-naim.com/s/2822.png?_=x"
        );
        assert_eq!(
            proxy_fetch_url("https://static.qobuz.com/c.jpg?w=600", "The Lioness"),
            "https://static.qobuz.com/c.jpg?w=600&_=The%20Lioness"
        );
    }

    #[test]
    fn switching_qobuz_tells_the_app_to_reload_its_services() {
        use super::format_services_changed_events;
        let [reload, changed] = format_services_changed_events(false);
        let reload: serde_json::Value = serde_json::from_str(&reload).unwrap();
        assert_eq!(
            reload,
            serde_json::json!({"reloadmusicapp_event": [{
                "action": "userdel", "cause": "spotify", "reload": 1, "user": "qobuz"
            }]})
        );
        assert_eq!(
            changed,
            r#"{"service_changed_event":[{"action":"serviceschanged"}]}"#
        );
        let [reload, _] = format_services_changed_events(true);
        assert!(reload.contains(r#""action":"useradd""#), "{reload}");
    }
}
