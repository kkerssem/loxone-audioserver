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

/// The `url` target of a cover URL through our cors-proxy, and whether its `sig` is valid;
/// `None` for any other URL.
fn proxied_cover_target(url: &str) -> Option<(String, bool)> {
    if !url.contains("/cors-proxy?") {
        return None;
    }
    let parsed = reqwest::Url::parse(url).ok()?;
    let (mut target, mut sig) = (None, None);
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "url" => target = Some(value.into_owned()),
            "sig" => sig = Some(value.into_owned()),
            _ => {}
        }
    }
    let target = target?;
    let signed = sig.is_some_and(|sig| crate::proxy_sign::verify(&target, &sig));
    Some((target, signed))
}

/// A cover URL read back from recents or favourites. One through our cors-proxy that is not
/// signed (stored before covers were signed) becomes its target, for the App to load
/// itself: never signed again here, as a stored cover may have come from metadata another
/// device controls, and signing its target would let the relay fetch it.
pub fn stored_cover(url: &str) -> String {
    match proxied_cover_target(url) {
        Some((target, false)) => target,
        _ => url.to_string(),
    }
}

/// Rewrite HTTPS cover URLs through the 7091 cors-proxy when configured.
pub fn apply_cover_proxy(state: &mut PlayerState, base: Option<&str>) {
    let Some(base) = base else {
        return;
    };
    if state.cover_url.is_empty() {
        return;
    }
    // Already ours and signed (a republished state). A cors-proxy URL without a valid
    // signature came from metadata: it is proxied as an ordinary cover, so the signature
    // covers that whole URL and never the target it names.
    if matches!(proxied_cover_target(&state.cover_url), Some((_, true))) {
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
    fn a_stored_unsigned_cover_becomes_its_target() {
        let stored =
            "http://10.0.0.1:7091/cors-proxy?url=https%3A%2F%2Fexample.com%2Fa.jpg&id=x&v=7";
        assert_eq!(stored_cover(stored), "https://example.com/a.jpg");
        let forged = format!("{stored}&sig=0000000000000000");
        assert_eq!(stored_cover(&forged), "https://example.com/a.jpg");
        let signed = proxied_cover_url("http://10.0.0.1:7091", "https://example.com/a.jpg", "x");
        assert_eq!(stored_cover(&signed), signed);
        assert_eq!(stored_cover("https://cdn/x.png"), "https://cdn/x.png");
        assert_eq!(stored_cover(""), "");
    }

    /// Metadata that names our relay with a forged target must not get a signature for that
    /// target: the whole URL is proxied (and signed) as an ordinary cover instead.
    #[test]
    fn a_forged_relay_cover_from_metadata_is_not_signed_for_its_target() {
        let forged = "http://x/cors-proxy?url=http%3A%2F%2F127.0.0.1%2Fapi%2Flogs&id=x";
        let mut state = PlayerState::idle(Playerid(1));
        state.cover_url = forged.into();
        apply_cover_proxy(&mut state, Some("http://10.0.0.1:7091"));
        assert!(!state
            .cover_url
            .contains(&crate::proxy_sign::sign("http://127.0.0.1/api/logs")));
        assert_eq!(
            state.cover_url,
            proxied_cover_url("http://10.0.0.1:7091", forged, "x")
        );
    }
}
