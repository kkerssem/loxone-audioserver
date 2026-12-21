//! The App's music login on 7091: `secure/authenticate/{user}/{tuple}/{ciphertext}`.
//!
//! The App (`_authenticate` in App 17.3's `AppHub.js`) encrypts the user's Miniserver token
//! with AES-CBC under a random key, and RSA-encrypts `{key hex}:{iv hex}:{Session-Token}`
//! with our public key (`audio/cfg/getkey/full`). We decrypt both, check that the session
//! token is this connection's, and ask the Miniserver whether the token is that user's, the
//! way the App checks a token itself: `jdev/sys/getkey`, then
//! `jdev/sys/checktoken/{hmac}/{user}?autht={hmac}&user={user}`.
//!
//! The outcome is only logged: the App is let in either way.
use std::time::Duration;

use anyhow::{bail, Context, Result};
use aws_lc_rs::cipher::{
    DecryptionContext, PaddedBlockDecryptingKey, UnboundCipherKey, AES_128, AES_256,
};
use aws_lc_rs::hmac;

use serde_json::Value;
use tracing::{debug, info, warn};

const MINISERVER_TIMEOUT: Duration = Duration::from_secs(5);

/// A decrypted App login: the Miniserver user and their token.
pub(crate) struct AppLogin {
    pub user: String,
    token: String,
}

impl std::fmt::Debug for AppLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppLogin")
            .field("user", &self.user)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// Decrypts the parameters of `secure/authenticate` as they arrive (URI-encoded), and checks
/// that they were made for the connection greeted with `session_token`.
pub(crate) fn decrypt_login(
    user: &str,
    tuple: &str,
    ciphertext: &str,
    session_token: &str,
    key: &rsa::PrivateKey,
) -> Result<AppLogin> {
    use base64::prelude::*;
    let user = urlencoding::decode(user).context("user is not URI-encoded")?;
    let tuple = urlencoding::decode(tuple).context("tuple is not URI-encoded")?;
    let ciphertext = urlencoding::decode(ciphertext).context("ciphertext is not URI-encoded")?;

    let tuple = BASE64_STANDARD
        .decode(tuple.trim())
        .context("tuple is not base64")?;
    let tuple = key
        .decrypt(rsa::Pkcs1v15Encrypt, &tuple)
        .map_err(|e| anyhow::anyhow!("decrypt tuple: {e}"))?;
    let tuple = String::from_utf8(tuple).context("tuple is not text")?;
    let mut parts = tuple.splitn(3, ':');
    let (Some(aes_key), Some(iv), Some(their_session)) = (parts.next(), parts.next(), parts.next())
    else {
        bail!("tuple is not key:iv:session");
    };
    if their_session != session_token {
        bail!("session token is not this connection's");
    }

    let aes_key = from_hex(aes_key).context("aes key is not hex")?;
    let iv: [u8; 16] = from_hex(iv)
        .context("iv is not hex")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("iv is not 16 bytes"))?;
    let algorithm = match aes_key.len() {
        32 => &AES_256,
        16 => &AES_128,
        n => bail!("aes key of {n} bytes"),
    };
    let cipher_key = UnboundCipherKey::new(algorithm, &aes_key)
        .and_then(PaddedBlockDecryptingKey::cbc_pkcs7)
        .map_err(|_| anyhow::anyhow!("aes key refused"))?;
    let mut token = BASE64_STANDARD
        .decode(ciphertext.trim())
        .context("ciphertext is not base64")?;
    let token = cipher_key
        .decrypt(&mut token, DecryptionContext::Iv128(iv.into()))
        .map_err(|_| anyhow::anyhow!("decrypt token"))?;
    let token = String::from_utf8(token.to_vec()).context("token is not text")?;
    Ok(AppLogin {
        user: user.into_owned(),
        token,
    })
}

/// What the Miniserver answered to `checktoken`.
#[derive(Debug, PartialEq)]
pub(crate) enum TokenCheck {
    /// Code 200: the token is the user's and still valid.
    Valid {
        valid_until: Option<i64>,
        rights: Option<i64>,
    },
    /// Any other code (401: unknown or expired token, …).
    Refused { code: i64 },
}

/// Asks the Miniserver at `base` (`http://{ip}`) whether the login's token is valid.
pub(crate) async fn check_with_miniserver(
    client: &reqwest::Client,
    base: &str,
    login: &AppLogin,
) -> Result<TokenCheck> {
    let user = urlencoding::encode(&login.user);
    let algorithm = hash_algorithm(client, base, &user).await;
    let path_hash = hashed_token(client, base, &login.token, algorithm).await?;
    let auth_hash = hashed_token(client, base, &login.token, algorithm).await?;
    let url =
        format!("{base}/jdev/sys/checktoken/{path_hash}/{user}?autht={auth_hash}&user={user}");
    let response = client.get(&url).send().await.context("checktoken")?;
    let status = response.status().as_u16() as i64;
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let code = ll_code(&body).unwrap_or(status);
    if code != 200 {
        return Ok(TokenCheck::Refused { code });
    }
    let value = &body["LL"]["value"];
    Ok(TokenCheck::Valid {
        valid_until: value["validUntil"].as_i64(),
        rights: value["tokenRights"].as_i64(),
    })
}

/// Decrypts the login and checks it with the Miniserver at `miniserver` (its IP, from
/// `audio/cfg/miniserverip`), logging the outcome. Returns whether to let the App in: not when
/// the login cannot be read or the Miniserver refuses the token. When the Miniserver's address
/// is not known yet or it does not answer, the App is let in, so an unreachable Miniserver does
/// not lock anyone out of the music.
pub(crate) async fn check_login(
    user: String,
    tuple: String,
    ciphertext: String,
    session_token: String,
    key: std::sync::Arc<(rsa::PrivateKey, rsa::PublicKey)>,
    miniserver: Option<String>,
) -> bool {
    let login = match decrypt_login(&user, &tuple, &ciphertext, &session_token, &key.0) {
        Ok(login) => login,
        Err(e) => {
            warn!(port = 7091, api = "remote", %user, error = %e, "app login could not be read");
            return false;
        }
    };
    let Some(miniserver) = miniserver else {
        info!(port = 7091, api = "remote", user = %login.user, "app login not checked: miniserver address not known yet");
        return true;
    };
    let client = crate::net_util::http_client(MINISERVER_TIMEOUT);
    match check_with_miniserver(&client, &format!("http://{miniserver}"), &login).await {
        Ok(TokenCheck::Valid {
            valid_until,
            rights,
        }) => {
            info!(
                port = 7091,
                api = "remote",
                user = %login.user,
                valid_until,
                rights,
                "app login valid on the miniserver"
            );
            true
        }
        Ok(TokenCheck::Refused { code }) => {
            warn!(
                port = 7091,
                api = "remote",
                user = %login.user,
                code,
                "app login refused by the miniserver"
            );
            false
        }
        Err(e) => {
            warn!(
                port = 7091,
                api = "remote",
                user = %login.user,
                %miniserver,
                error = %e,
                "app login not checked: miniserver unreachable"
            );
            true
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HashAlgorithm {
    Sha1,
    Sha256,
}

/// The user's hash algorithm from `getkey2` (SHA1 when it does not say, as the App assumes).
async fn hash_algorithm(client: &reqwest::Client, base: &str, user: &str) -> HashAlgorithm {
    let url = format!("{base}/jdev/sys/getkey2/{user}");
    let body: Value = match client.get(&url).send().await {
        Ok(response) => response.json().await.unwrap_or(Value::Null),
        Err(e) => {
            debug!(error = %e, "miniserver getkey2 failed; assuming sha1");
            Value::Null
        }
    };
    match body["LL"]["value"]["hashAlg"].as_str() {
        Some(alg) if alg.eq_ignore_ascii_case("SHA256") => HashAlgorithm::Sha256,
        _ => HashAlgorithm::Sha1,
    }
}

/// `HMAC(token, key)` in hex, with a fresh one-time key from `jdev/sys/getkey`.
async fn hashed_token(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    algorithm: HashAlgorithm,
) -> Result<String> {
    let body: Value = client
        .get(format!("{base}/jdev/sys/getkey"))
        .send()
        .await
        .context("getkey")?
        .json()
        .await
        .context("getkey answer is not json")?;
    let key = body["LL"]["value"]
        .as_str()
        .context("getkey answer without a key")?;
    Ok(hmac_hex(token, &from_hex(key)?, algorithm))
}

fn hmac_hex(message: &str, key: &[u8], algorithm: HashAlgorithm) -> String {
    let algorithm = match algorithm {
        HashAlgorithm::Sha1 => hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        HashAlgorithm::Sha256 => hmac::HMAC_SHA256,
    };
    let tag = hmac::sign(&hmac::Key::new(algorithm, key), message.as_bytes());
    tag.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// `LL.Code` (or `code`), a number or a numeric string.
fn ll_code(body: &Value) -> Option<i64> {
    let code = body["LL"].get("Code").or_else(|| body["LL"].get("code"))?;
    code.as_i64()
        .or_else(|| code.as_str().and_then(|s| s.trim().parse().ok()))
}

fn from_hex(text: &str) -> Result<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        bail!("odd number of hex digits");
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).context("not hex"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::cipher::{EncryptionContext, PaddedBlockEncryptingKey};
    use base64::prelude::*;
    use std::sync::{Arc, Mutex};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The parameters as the App builds them.
    fn app_params(public: &rsa::PublicKey, session: &str, token: &str) -> (String, String) {
        let aes_key = [7u8; 32];
        let iv = [9u8; 16];
        let key =
            PaddedBlockEncryptingKey::cbc_pkcs7(UnboundCipherKey::new(&AES_256, &aes_key).unwrap())
                .unwrap();
        let mut data = token.as_bytes().to_vec();
        key.less_safe_encrypt(&mut data, EncryptionContext::Iv128(iv.into()))
            .unwrap();
        let tuple = format!("{}:{}:{session}", hex(&aes_key), hex(&iv));
        let tuple = public
            .encrypt(&mut rand::rng(), rsa::Pkcs1v15Encrypt, tuple.as_bytes())
            .unwrap();
        (
            urlencoding::encode(&BASE64_STANDARD.encode(tuple)).into_owned(),
            urlencoding::encode(&BASE64_STANDARD.encode(data)).into_owned(),
        )
    }

    fn keys() -> (rsa::PrivateKey, rsa::PublicKey) {
        let private = rsa::PrivateKey::new(&mut rand::rng(), 1024).unwrap();
        let public = rsa::PublicKey::from(&private);
        (private, public)
    }

    #[test]
    fn the_apps_login_decrypts_for_its_own_connection_only() {
        let (private, public) = keys();
        let (tuple, cipher) = app_params(&public, "session-1", "the-users-token");
        let login = decrypt_login("j%C3%B6rg", &tuple, &cipher, "session-1", &private).unwrap();
        assert_eq!(login.user, "jörg");
        assert_eq!(login.token, "the-users-token");
        assert!(!format!("{login:?}").contains("the-users-token"));

        let err = decrypt_login("u", &tuple, &cipher, "session-2", &private).unwrap_err();
        assert!(err.to_string().contains("session"), "{err}");
        let (other, _) = keys();
        assert!(decrypt_login("u", &tuple, &cipher, "session-1", &other).is_err());
        assert!(decrypt_login("u", "not%20base64", &cipher, "session-1", &private).is_err());
        assert!(decrypt_login("u", &tuple, "AAAA", "session-1", &private).is_err());
    }

    #[test]
    fn hmac_matches_known_values() {
        // RFC 2202 / 4231 test case 2.
        assert_eq!(
            hmac_hex("what do ya want for nothing?", b"Jefe", HashAlgorithm::Sha1),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        assert_eq!(
            hmac_hex(
                "what do ya want for nothing?",
                b"Jefe",
                HashAlgorithm::Sha256
            ),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert!(from_hex("abc").is_err());
        assert!(from_hex("zz").is_err());
    }

    #[test]
    fn the_miniserver_code_is_read_as_number_or_text() {
        assert_eq!(
            ll_code(&serde_json::json!({"LL": {"Code": "200"}})),
            Some(200)
        );
        assert_eq!(
            ll_code(&serde_json::json!({"LL": {"code": 401}})),
            Some(401)
        );
        assert_eq!(ll_code(&serde_json::json!({})), None);
    }

    /// A Miniserver that knows one user's token and hands out one-time keys.
    async fn fake_miniserver(
        user: &'static str,
        token: &'static str,
        hash_alg: &'static str,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use axum::extract::{Path, Query};
        use axum::routing::get;
        use std::collections::HashMap;
        const KEY: &str = "4a656665";
        let seen = Arc::new(Mutex::new(Vec::new()));
        let algorithm = if hash_alg == "SHA256" {
            HashAlgorithm::Sha256
        } else {
            HashAlgorithm::Sha1
        };
        let expected = hmac_hex(token, &from_hex(KEY).unwrap(), algorithm);
        let log = Arc::clone(&seen);
        let app = axum::Router::new()
            .route(
                "/jdev/sys/getkey",
                get(|| async { axum::Json(serde_json::json!({"LL": {"value": KEY, "Code": "200"}})) }),
            )
            .route(
                "/jdev/sys/getkey2/{user}",
                get(move || async move {
                    axum::Json(serde_json::json!({"LL": {"value": {"key": KEY, "salt": "00", "hashAlg": hash_alg}, "Code": "200"}}))
                }),
            )
            .route(
                "/jdev/sys/checktoken/{hash}/{user}",
                get(
                    move |Path((hash, who)): Path<(String, String)>,
                          Query(query): Query<HashMap<String, String>>| {
                        let log = Arc::clone(&log);
                        let expected = expected.clone();
                        async move {
                            log.lock().unwrap().push(format!("{who} {}", query["user"]));
                            let ok = who == user && hash == expected && query["autht"] == expected;
                            let code = if ok { "200" } else { "401" };
                            axum::Json(serde_json::json!({"LL": {
                                "value": {"validUntil": 512345678, "tokenRights": 4},
                                "Code": code
                            }}))
                        }
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (base, seen)
    }

    fn login(user: &str, token: &str) -> AppLogin {
        AppLogin {
            user: user.into(),
            token: token.into(),
        }
    }

    #[tokio::test]
    async fn the_miniserver_confirms_the_users_own_token() {
        let client = reqwest::Client::new();
        for alg in ["SHA1", "SHA256"] {
            let (base, seen) = fake_miniserver("anna", "tok", alg).await;
            let check = check_with_miniserver(&client, &base, &login("anna", "tok")).await;
            assert_eq!(
                check.unwrap(),
                TokenCheck::Valid {
                    valid_until: Some(512345678),
                    rights: Some(4)
                },
                "{alg}"
            );
            let refused = check_with_miniserver(&client, &base, &login("anna", "other")).await;
            assert_eq!(refused.unwrap(), TokenCheck::Refused { code: 401 });
            let refused = check_with_miniserver(&client, &base, &login("bob", "tok")).await;
            assert_eq!(refused.unwrap(), TokenCheck::Refused { code: 401 });
            assert_eq!(seen.lock().unwrap()[0], "anna anna");
        }
    }

    #[tokio::test]
    async fn an_unreachable_miniserver_is_an_error() {
        let client = crate::net_util::http_client(Duration::from_secs(2));
        let base = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        assert!(check_with_miniserver(&client, &base, &login("a", "t"))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn only_a_refused_or_unreadable_login_is_kept_out() {
        let (private, public) = keys();
        let key = Arc::new((private, public.clone()));
        let (tuple, cipher) = app_params(&public, "s", "tok");
        let (base, seen) = fake_miniserver("anna", "tok", "SHA1").await;
        let host = base.trim_start_matches("http://").to_string();
        let check = |user: &str, session: &str, miniserver: Option<String>| {
            check_login(
                user.into(),
                tuple.clone(),
                cipher.clone(),
                session.into(),
                Arc::clone(&key),
                miniserver,
            )
        };
        assert!(check("anna", "s", Some(host.clone())).await, "valid token");
        assert_eq!(seen.lock().unwrap().len(), 1, "checked with the miniserver");
        assert!(!check("bob", "s", Some(host)).await, "another user's token");
        assert!(
            !check("anna", "other", Some(base.clone())).await,
            "made for another connection"
        );
        assert!(check("anna", "s", None).await, "miniserver not known yet");
        let unreachable = "127.0.0.1:1".to_string();
        assert!(
            check("anna", "s", Some(unreachable)).await,
            "miniserver down"
        );
    }
}
