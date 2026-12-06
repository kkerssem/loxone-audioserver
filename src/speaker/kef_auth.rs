//! The KEF W2 authenticated API (firmware 3.0, "security enhancements to meet EU RED"): some
//! `setData` writes (the play mode) answer HTTP 401 on port 80 and are taken only over TLS port
//! 4430, signed with HMAC-SHA256.
//!
//! The scheme follows what KEF Connect does, as recovered by
//! [go-kef-w2](https://github.com/hilli/go-kef-w2) (`kefw2/auth.go`, MIT):
//!
//! - **User:** KEF Connect's fallback user, a fixed UUID, with the password
//!   `hex(md5("yek_" + user + "_user"))`. It is added to the speaker once with an unsigned
//!   `webserver:addUser` on port 4430; adding it again answers HTTP 500 "given name already
//!   exists", which counts as added.
//! - **Signature:** a 6-byte random nonce, base64 (`nonce`), and base64 again (`nonce_b64`);
//!   key `sha256(nonce + password)`; HMAC over `user.nonce_b64.timestamp_ms.url.body` with the
//!   full request URL; header `HMAC_SHA256 base64(user).nonce_b64.timestamp_ms.base64(hmac)`.
//! - **TLS:** the speaker's certificate comes from KEF's own CA and is not checked.
//!
//! Verified on an LS60 with firmware 3.0.132 (2026-12-06).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use aws_lc_rs::{digest, hmac, rand::SecureRandom};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use tracing::info;

/// KEF Connect's fallback user (when the app has no device id).
const USER: &str = "7f3c2a91-4d0b-4f65-9b3a-8e2f1c6d4a13";
/// `hex(md5("yek_" + USER + "_user"))`, fixed because the user is.
const PASSWORD: &str = "92313c2d5b721cd1541642a5f3db3db0";
const PORT: u16 = 4430;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Signed `setData` on one KEF's port 4430.
pub struct KefAuth {
    http: reqwest::Client,
    url: String,
    /// The user was added (or found) since the audioserver started.
    user_added: AtomicBool,
}

impl KefAuth {
    pub fn new(host: &str) -> Self {
        Self::at(format!("https://{host}:{PORT}/api/setData"))
    }

    fn at(url: String) -> Self {
        let http = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .danger_accept_invalid_certs(true)
            .build()
            .expect("http client");
        Self {
            http,
            url,
            user_added: AtomicBool::new(false),
        }
    }

    /// `setData` signed as KEF Connect's user, adding the user to the speaker when it does not
    /// know it yet.
    pub async fn set_data(&self, path: &str, role: &str, value: Value) -> Result<()> {
        let body = json!({ "path": path, "role": role, "value": value }).to_string();
        let status = self.send_signed(&body).await?;
        if status == reqwest::StatusCode::UNAUTHORIZED && !self.user_added.load(Ordering::Relaxed) {
            self.add_user().await?;
            let status = self.send_signed(&body).await?;
            return check(path, status);
        }
        check(path, status)
    }

    async fn send_signed(&self, body: &str) -> Result<reqwest::StatusCode> {
        let mut nonce = [0u8; 6];
        aws_lc_rs::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| anyhow::anyhow!("no random nonce"))?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let response = self
            .http
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header(
                "Authorization",
                authorization(&self.url, body, &nonce, timestamp),
            )
            .body(body.to_string())
            .send()
            .await
            .context("kef authenticated setData")?;
        Ok(response.status())
    }

    async fn add_user(&self) -> Result<()> {
        let body = json!({
            "path": "webserver:addUser",
            "role": "activate",
            "value": { "name": USER, "password": PASSWORD, "title": "" },
        });
        let response = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .await
            .context("kef addUser")?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() && !text.contains("already exists") {
            bail!("kef addUser: http {status}");
        }
        self.user_added.store(true, Ordering::Relaxed);
        info!(url = %self.url, "kef authenticated api user added");
        Ok(())
    }
}

fn check(path: &str, status: reqwest::StatusCode) -> Result<()> {
    if !status.is_success() {
        bail!("kef authenticated setData {path}: http {status}");
    }
    Ok(())
}

/// The `Authorization` header for a POST of `body` to `url` (see the module docs).
fn authorization(url: &str, body: &str, nonce: &[u8; 6], timestamp_ms: u128) -> String {
    let nonce = STANDARD.encode(nonce);
    let nonce_b64 = STANDARD.encode(&nonce);
    let key = digest::digest(&digest::SHA256, format!("{nonce}{PASSWORD}").as_bytes());
    let key = hmac::Key::new(hmac::HMAC_SHA256, key.as_ref());
    let canonical = format!("{USER}.{nonce_b64}.{timestamp_ms}.{url}.{body}");
    let signature = STANDARD.encode(hmac::sign(&key, canonical.as_bytes()));
    format!(
        "HMAC_SHA256 {}.{nonce_b64}.{timestamp_ms}.{signature}",
        STANDARD.encode(USER)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, http::HeaderMap, routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    /// A speaker's port 4430: refuses signed writes until the user is added.
    #[derive(Clone, Default)]
    struct Speaker {
        users: Arc<Mutex<Vec<String>>>,
        writes: Arc<Mutex<Vec<Value>>>,
    }

    async fn set_data(
        State(speaker): State<Speaker>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (axum::http::StatusCode, String) {
        use axum::http::StatusCode;
        if body["path"] == "webserver:addUser" {
            let mut users = speaker.users.lock().unwrap();
            let name = body["value"]["name"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            if users.contains(&name) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "given name already exists".into(),
                );
            }
            users.push(name);
            return (StatusCode::OK, "null".into());
        }
        let signed = headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|h| h.starts_with(&format!("HMAC_SHA256 {}.", STANDARD.encode(USER))));
        if !signed || !speaker.users.lock().unwrap().iter().any(|u| u == USER) {
            return (StatusCode::UNAUTHORIZED, "Forbidden".into());
        }
        speaker.writes.lock().unwrap().push(body);
        (StatusCode::OK, "{}".into())
    }

    #[tokio::test]
    async fn adds_the_user_once_then_signs_writes() {
        let speaker = Speaker::default();
        let app = Router::new()
            .route("/api/setData", post(set_data))
            .with_state(speaker.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let auth = KefAuth::at(format!("http://{addr}/api/setData"));
        let mode = json!({"type": "playerPlayMode", "playerPlayMode": "repeatAll"});
        auth.set_data("settings:/mediaPlayer/playMode", "value", mode.clone())
            .await
            .unwrap();
        auth.set_data("settings:/mediaPlayer/playMode", "value", mode)
            .await
            .unwrap();
        assert_eq!(speaker.users.lock().unwrap().as_slice(), [USER]);
        assert_eq!(speaker.writes.lock().unwrap().len(), 2);

        // A speaker that already knows the user (another audioserver, or a restart).
        let again = KefAuth::at(format!("http://{addr}/api/setData"));
        speaker.users.lock().unwrap().clear();
        again.add_user().await.unwrap();
        again.add_user().await.unwrap();
        assert!(again.user_added.load(Ordering::Relaxed));
    }

    #[test]
    fn the_signature_covers_url_body_nonce_and_time() {
        let url = "https://192.0.2.21:4430/api/setData";
        let body = r#"{"path":"p","role":"value","value":1}"#;
        let nonce = [1, 2, 3, 4, 5, 6];
        let base = authorization(url, body, &nonce, 1);
        assert_ne!(
            base,
            authorization("https://192.0.2.22:4430/api/setData", body, &nonce, 1)
        );
        assert_ne!(
            base,
            authorization(url, r#"{"path":"p","role":"value","value":2}"#, &nonce, 1)
        );
        assert_ne!(base, authorization(url, body, &[1, 2, 3, 4, 5, 7], 1));
        assert_ne!(base, authorization(url, body, &nonce, 2));
        assert_eq!(base, authorization(url, body, &nonce, 1), "deterministic");
    }

    #[test]
    fn a_refused_write_is_an_error() {
        assert!(check("p", reqwest::StatusCode::OK).is_ok());
        let refused = check(
            "settings:/mediaPlayer/playMode",
            reqwest::StatusCode::UNAUTHORIZED,
        )
        .unwrap_err()
        .to_string();
        assert!(refused.contains("401"), "{refused}");
        assert!(refused.contains("playMode"), "{refused}");
    }

    #[test]
    fn signature_matches_kef_connect() {
        // Computed independently (Python) from the scheme in the module docs; it also pins
        // PASSWORD.
        assert_eq!(
            authorization(
                "https://192.0.2.21:4430/api/setData",
                r#"{"path":"p","role":"value","value":1}"#,
                &[1, 2, 3, 4, 5, 6],
                1_796_551_954_328,
            ),
            "HMAC_SHA256 N2YzYzJhOTEtNGQwYi00ZjY1LTliM2EtOGUyZjFjNmQ0YTEz.QVFJREJBVUc=.\
             1796551954328.U2ZJ73mlg8dAIIC/IsL4MEJic8TC/z9xjhgChDeIk1w="
        );
    }
}
