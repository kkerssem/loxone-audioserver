//! Loxone presentation layer: cover proxy, UI envelope, EQ for wire snapshots.

use crate::loxone_config::LoxoneRuntimeState;
use crate::player_state::{enrich_for_loxone_ui, PlayerState, Playerid};
use crate::zone_equalizer::{bands_to_settings_string, get_bands};

/// `url` through the 7091 cors-proxy at `base`, signed ([`crate::proxy_sign`]); `id` names
/// the cover (the album, or `x`).
pub fn proxied_cover_url(base: &str, url: &str, id: &str) -> String {
    format!(
        "{}/cors-proxy?url={}&id={}&sig={}",
        base,
        urlencoding::encode(url),
        urlencoding::encode(id),
        crate::proxy_sign::sign(url)
    )
}

/// A cover URL through our cors-proxy with a valid signature: one stored before covers were
/// signed (recents, favourites) is signed again. Any other URL is returned as it is.
pub fn resign_proxied_cover(url: &str) -> String {
    let Some((base, _)) = url.split_once("/cors-proxy?") else {
        return url.to_string();
    };
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    let (mut target, mut id, mut sig, mut revision) = (None, None, None, None);
    for (key, value) in parsed.query_pairs() {
        let value = Some(value.into_owned());
        match key.as_ref() {
            "url" => target = value,
            "id" => id = value,
            "sig" => sig = value,
            "v" => revision = value,
            _ => {}
        }
    }
    let Some(target) = target else {
        return url.to_string();
    };
    if sig.is_some_and(|sig| crate::proxy_sign::verify(&target, &sig)) {
        return url.to_string();
    }
    let mut signed = proxied_cover_url(base, &target, id.as_deref().unwrap_or("x"));
    if let Some(revision) = revision {
        signed.push_str("&v=");
        signed.push_str(&urlencoding::encode(&revision));
    }
    signed
}

/// Rewrite HTTPS cover URLs through the 7091 cors-proxy when configured.
pub fn apply_cover_proxy(state: &mut PlayerState, base: Option<&str>) {
    let Some(base) = base else {
        return;
    };
    if state.cover_url.is_empty() {
        return;
    }
    if state.cover_url.contains("/cors-proxy?") {
        state.cover_url = resign_proxied_cover(&state.cover_url);
        return;
    }
    let id = if state.album.is_empty() {
        "x".to_string()
    } else {
        state.album.clone()
    };
    state.cover_url = proxied_cover_url(base, &state.cover_url, &id);
    // The App only reloads a cover whose URL changed; `v` (ignored by the proxy) makes a
    // restarted stream with the same icon a new URL.
    if !state.cover_revision.is_empty() {
        state.cover_url.push_str("&v=");
        state
            .cover_url
            .push_str(&urlencoding::encode(&state.cover_revision));
    }
}

/// Loxone UI envelope + cover proxy; optional runtime EQ for status queries.
pub fn enrich_zone_state(
    mut state: PlayerState,
    playerid: Playerid,
    zone_name: Option<&str>,
    runtime: Option<&LoxoneRuntimeState>,
    audioserver_serial: &str,
    cover_proxy_base: &str,
) -> PlayerState {
    enrich_for_loxone_ui(&mut state, zone_name, Some(audioserver_serial));
    apply_cover_proxy(&mut state, Some(cover_proxy_base));
    if runtime.is_some() {
        state.equalizer_settings = bands_to_settings_string(&get_bands(playerid));
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player_state::{player_state_for_protocol, Mode, Playerid};
    use crate::radio::{build_radio_player_state, ResolvedRadioStream};

    #[test]
    fn enrich_zone_state_applies_eq_when_runtime_present() {
        let resolved = ResolvedRadioStream {
            audiopath: "tunein:station:1".into(),
            stream_url: "http://example/stream".into(),
            content_type: "audio/mpeg".into(),
            title: "FM".into(),
            cover_url: None,
            is_custom: false,
        };
        let base =
            build_radio_player_state(Playerid(2), Some("Kitchen"), &resolved, Mode::Play, 50.0);
        let mut runtime = LoxoneRuntimeState::default();
        let state = enrich_zone_state(
            base,
            Playerid(2),
            Some("Kitchen"),
            Some(&runtime),
            "504f94ff1bb3",
            "http://10.0.0.1:7091",
        );
        assert!(!state.equalizer_settings.is_empty());
        let _ = &mut runtime;
    }

    #[test]
    fn apply_cover_proxy_wraps_https_url() {
        let mut state = player_state_for_protocol(Playerid(1), Some("Zone"), Some("ABC"));
        state.cover_url = "https://static.qobuz.com/cover.jpg".into();
        state.album = "Album".into();
        apply_cover_proxy(&mut state, Some("http://192.168.1.50:7091"));
        assert!(state
            .cover_url
            .starts_with("http://192.168.1.50:7091/cors-proxy?url="));
        assert!(state.cover_url.contains("id=Album"));
    }

    #[test]
    fn apply_cover_proxy_adds_cover_revision() {
        let mut state = PlayerState::idle(Playerid(3));
        state.cover_url = "https://media.focal-naim.com/stations/2822.png".into();
        state.cover_revision = "553214760".into();
        apply_cover_proxy(&mut state, Some("http://192.168.1.50:7091"));
        assert!(
            state.cover_url.ends_with("&v=553214760"),
            "{}",
            state.cover_url
        );
        assert!(
            !state.cover_url.contains('#'),
            "source URL is passed unchanged"
        );
    }

    #[test]
    fn apply_cover_proxy_skips_empty_and_already_proxied() {
        let mut state = player_state_for_protocol(Playerid(1), None, None);
        apply_cover_proxy(&mut state, Some("http://10.0.0.1:7091"));
        assert_eq!(state.cover_url, "");

        let signed = proxied_cover_url("http://10.0.0.1:7091", "https://example.com/a.jpg", "x");
        state.cover_url = signed.clone();
        apply_cover_proxy(&mut state, Some("http://192.168.1.2:7091"));
        assert_eq!(state.cover_url, signed);
    }

    #[test]
    fn a_stored_unsigned_cover_is_signed_again() {
        let stored =
            "http://10.0.0.1:7091/cors-proxy?url=https%3A%2F%2Fexample.com%2Fa.jpg&id=Al%20bum&v=7";
        let signed = resign_proxied_cover(stored);
        assert_eq!(
            signed,
            format!(
                "{}&v=7",
                proxied_cover_url(
                    "http://10.0.0.1:7091",
                    "https://example.com/a.jpg",
                    "Al bum"
                )
            )
        );
        assert_eq!(resign_proxied_cover(&signed), signed, "already signed");
        let forged = stored.replace("&v=7", "&sig=0000000000000000");
        assert!(resign_proxied_cover(&forged)
            .contains(&crate::proxy_sign::sign("https://example.com/a.jpg")));
        assert_eq!(
            resign_proxied_cover("https://cdn/x.png"),
            "https://cdn/x.png"
        );
        assert_eq!(resign_proxied_cover(""), "");
    }
}
