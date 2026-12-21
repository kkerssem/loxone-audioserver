//! Secure auth and getkey handlers (7091 Web UI bootstrap).
//!
//! Port **7091** `secure/authenticate` decrypts the App's login and checks it with the Miniserver
//! before answering ([`app_login`](super::super::app_login)): an unreadable login or a token the
//! Miniserver refuses is answered `authentication failed`, which makes the App close the
//! connection. When the Miniserver is unknown or unreachable the App is let in. Pairing on port
//! **7095** is in [`secure_session.rs`](../../miniserver/secure_session.rs).
//! See [web-ui-protocol.md](../../../docs/web-ui-protocol.md#secureauthenticateusertupleciphertext).
use base64::prelude::*;
use matchit::Params;
use rsa::pkcs8::{EncodePublicKey, LineEnding};
use serde_json::json;

use anyhow::Context;

use crate::miniserver;
use crate::wire_response::build_wire_result_response;

use super::super::Api;
use tracing::debug;

impl Api {
    pub(in crate::remote) async fn authenticate(
        &self,
        command: &str,
        params: &Params<'_, '_>,
    ) -> anyhow::Result<String> {
        let user = params.get("user").context("Missing parameter user")?;
        let tuple = params.get("tuple").context("Missing parameter tuple")?;
        let ciphertext = params
            .get("ciphertext")
            .context("Missing parameter ciphertext")?;
        let allowed = super::super::app_login::check_login(
            user.to_string(),
            tuple.to_string(),
            ciphertext.to_string(),
            self.session_token.clone(),
            std::sync::Arc::clone(&self.app_config.key_pair),
            miniserver::miniserver_host(),
        )
        .await;
        let result = if allowed {
            "authentication successful"
        } else {
            "authentication failed"
        };
        build_wire_result_response("authenticate_result", json!(result), Some(command), &[])
    }

    pub(in crate::remote) fn authenticate_false(
        &self,
        command: &str,
        params: &Params,
    ) -> anyhow::Result<String> {
        let _user = params.get("user").context("Missing parameter user")?;
        let _signature = params
            .get("signature")
            .context("Missing parameter signature")?;
        // Intentional stub logout — same security model as authenticate.
        build_wire_result_response("authenticate_result", json!([]), Some(command), &[])
    }

    pub(in crate::remote) fn get_key(&self, command: &str) -> anyhow::Result<String> {
        self.get_key_response(command, false)
    }

    pub(in crate::remote) fn get_key_full(&self, command: &str) -> anyhow::Result<String> {
        self.get_key_response(command, true)
    }

    pub(in crate::remote) fn get_key_response(
        &self,
        command: &str,
        full: bool,
    ) -> anyhow::Result<String> {
        let public_key = &self.app_config.key_pair.1;
        if let Some(fp) = miniserver::audioserver_spki_fingerprint(public_key) {
            debug!(
                port = 7091,
                api = "remote",
                audioserver_pubkey_fp = %fp,
                full,
                "remote getkey served audioserver pubkey"
            );
        }
        let public_key_pem = public_key.to_public_key_pem(LineEnding::default())?;
        let entry = if full {
            json!({ "pubkey": public_key_pem })
        } else {
            json!({
                "pubkey": BASE64_STANDARD_NO_PAD.encode(&public_key_pem),
                "exp": 65537,
            })
        };
        build_wire_result_response("getkey_result", json!([entry]), Some(command), &[])
    }
}
