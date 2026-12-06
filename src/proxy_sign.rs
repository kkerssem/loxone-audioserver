//! Signatures on the 7091 relay URLs the audioserver builds (covers, speaker streams).
//!
//! The relay fetches what a URL names and answers it to whoever asks, so without a
//! signature any LAN host, or a web page in a LAN browser, could use it to read the router,
//! the speakers' APIs or the admin page. It only fetches URLs this audioserver signed.
//!
//! The key comes from the audioserver's saved RSA key ([`init`]), so a cover URL stored in
//! recents or favourites stays valid across restarts. Until [`init`] runs (tests) a random
//! key is used.

use std::sync::OnceLock;

use aws_lc_rs::{constant_time, hmac, rand::SecureRandom};

/// Hex characters of the HMAC-SHA256 tag kept in a URL (64 bits).
const SIGNATURE_HEX_LEN: usize = 16;

static KEY: OnceLock<hmac::Key> = OnceLock::new();

/// Derive the signing key from `secret` (the audioserver's private key). Only the first call
/// counts.
pub fn init(secret: &[u8]) {
    let _ = KEY.set(hmac::Key::new(hmac::HMAC_SHA256, secret));
}

fn key() -> &'static hmac::Key {
    KEY.get_or_init(|| {
        let mut secret = [0u8; 32];
        aws_lc_rs::rand::SystemRandom::new()
            .fill(&mut secret)
            .expect("system random");
        hmac::Key::new(hmac::HMAC_SHA256, &secret)
    })
}

/// The signature of `url` (trimmed) for a relay URL.
pub fn sign(url: &str) -> String {
    let tag = hmac::sign(key(), url.trim().as_bytes());
    let mut hex = String::with_capacity(SIGNATURE_HEX_LEN);
    for byte in &tag.as_ref()[..SIGNATURE_HEX_LEN / 2] {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Whether `signature` is [`sign`]`(url)`.
pub fn verify(url: &str, signature: &str) -> bool {
    signature.len() == SIGNATURE_HEX_LEN
        && constant_time::verify_slices_are_equal(sign(url).as_bytes(), signature.as_bytes())
            .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_verifies_only_its_own_url() {
        let signature = sign("https://example.org/a.jpg");
        assert_eq!(signature.len(), SIGNATURE_HEX_LEN);
        assert!(verify("https://example.org/a.jpg", &signature));
        assert!(verify(" https://example.org/a.jpg ", &signature), "trimmed");
        assert!(!verify("https://example.org/b.jpg", &signature));
        assert!(!verify("http://192.168.1.1/", &signature));
        assert!(!verify("https://example.org/a.jpg", ""));
        assert!(!verify("https://example.org/a.jpg", &signature[..8]));
    }
}
