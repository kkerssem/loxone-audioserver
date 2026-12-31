//! Loxone presentation layer: cover proxy, UI envelope, EQ for wire snapshots.

use crate::loxone_config::LoxoneRuntimeState;
use crate::player_state::{enrich_for_loxone_ui, PlayerState, Playerid};
use crate::zone_equalizer::{bands_to_settings_string, get_bands};

/// The cover relay path the 17.x App can also reach through the Miniserver: a cover whose
/// path holds `imgcache` and that fails to load directly is asked for again at
/// `{connection}/proxy/{viaproxy}{path}`, which the Miniserver relays to 7091 over TLS. That
/// is the only way a cover loads in the Web UI over HTTPS or in the App away from home. See
/// [docs/web-ui-protocol.md](../docs/web-ui-protocol.md#album-art-coverurl-and-cors-proxy).
pub const IMGCACHE_RELAY_PATH: &str = "/imgcache/cors-proxy";

/// This audioserver's uuid in the Miniserver's structure (`uuid` in `setconfig`), the
/// `viaproxy` of cover URLs; set only while the admin page serves port 80, where the
/// port-less cover URL lands on the LAN.
static COVER_VIAPROXY: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Sets (or clears) the `viaproxy` uuid of cover URLs built from now on.
pub fn set_cover_viaproxy(uuid: Option<&str>) {
    let uuid = uuid.map(str::trim).filter(|u| !u.is_empty());
    let serves_port_80 = crate::admin::Settings::port_from_init() == Some(80);
    *COVER_VIAPROXY.write().unwrap_or_else(|e| e.into_inner()) =
        uuid.filter(|_| serves_port_80).map(str::to_string);
}

fn cover_viaproxy() -> Option<String> {
    COVER_VIAPROXY
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// `url` through the cors-proxy at `base`, signed ([`crate::proxy_sign`]); `id` names the
/// cover (the album, or `x`).
pub fn proxied_cover_url(base: &str, url: &str, id: &str) -> String {
    cover_url_for(base, url, id, cover_viaproxy().as_deref())
}

/// The cover URL for `viaproxy`: with one, `http://{host}/imgcache/cors-proxy?…&viaproxy=…`
/// with no port, because the App takes the port of its Miniserver retry from the cover URL
/// when its own connection has none (HTTPS on 443); without, `{base}/cors-proxy?…`.
fn cover_url_for(base: &str, url: &str, id: &str, viaproxy: Option<&str>) -> String {
    let query = format!(
        "url={}&id={}&sig={}",
        urlencoding::encode(url),
        urlencoding::encode(id),
        crate::proxy_sign::sign(url)
    );
    let portless = |base: &str| {
        let mut parsed = reqwest::Url::parse(base).ok()?;
        parsed.set_port(None).ok()?;
        Some(parsed.as_str().trim_end_matches('/').to_string())
    };
    match viaproxy.and_then(|uuid| Some((portless(base)?, uuid))) {
        Some((host, uuid)) => format!(
            "{host}{IMGCACHE_RELAY_PATH}?{query}&viaproxy={}",
            urlencoding::encode(uuid)
        ),
        None => format!("{base}/cors-proxy?{query}"),
    }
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

/// The covers of browse or search items (station logos, custom stream covers) through the
/// cors-proxy at `base`, as a playing zone's cover is ([`apply_cover_proxy`]): the Web UI over
/// HTTPS blocks an `http:` logo, and the App's cover cache reads an image only where the
/// relay or the Miniserver lets it.
pub(crate) fn proxy_item_covers(items: &mut [crate::remote::BrowseResultItem], base: &str) {
    for item in items {
        for cover in [&mut item.coverurl, &mut item.thumbnail]
            .into_iter()
            .flatten()
        {
            let ours = matches!(proxied_cover_target(cover), Some((_, true)));
            if !cover.is_empty() && !ours {
                *cover = proxied_cover_url(base, cover, "x");
            }
        }
    }
}

/// [`proxy_item_covers`] for every category of a global search answer.
pub(crate) fn proxy_search_covers(body: &mut crate::remote::GlobalSearchResultBody, base: &str) {
    let Some(result) = body.result.as_mut() else {
        return;
    };
    for category in [
        &mut result.tracks,
        &mut result.albums,
        &mut result.artists,
        &mut result.playlists,
        &mut result.shows,
        &mut result.episodes,
        &mut result.station,
        &mut result.custom,
        &mut result.airable,
    ]
    .into_iter()
    .flatten()
    {
        proxy_item_covers(&mut category.items, base);
    }
    if let Some(top) = result.topresults.as_mut() {
        for items in [
            &mut top.tracks,
            &mut top.albums,
            &mut top.artists,
            &mut top.playlists,
        ] {
            proxy_item_covers(items, base);
        }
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
            quality: None,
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

    /// With the audioserver's uuid the cover takes the `imgcache` path the 17.x App retries
    /// through the Miniserver, with no port so the retry keeps the Miniserver's own port.
    #[test]
    fn a_cover_with_viaproxy_is_portless_on_the_imgcache_path() {
        let url = cover_url_for(
            "http://192.168.1.50:7091",
            "https://cdn/a.jpg",
            "Album",
            Some("20b716cd-039b-d26e-ffff8d4e3d0e32ae"),
        );
        let sig = crate::proxy_sign::sign("https://cdn/a.jpg");
        assert_eq!(
            url,
            format!(
                "http://192.168.1.50/imgcache/cors-proxy?url=https%3A%2F%2Fcdn%2Fa.jpg&id=Album&sig={sig}&viaproxy=20b716cd-039b-d26e-ffff8d4e3d0e32ae"
            )
        );
        // Still recognised as our signed relay: not wrapped again, read back as itself.
        assert_eq!(stored_cover(&url), url);
        let mut state = PlayerState::idle(Playerid(1));
        state.cover_url = url.clone();
        apply_cover_proxy(&mut state, Some("http://192.168.1.50:7091"));
        assert_eq!(state.cover_url, url);
        assert_eq!(
            crate::qobuz::unproxied_cover(&url),
            "https://cdn/a.jpg",
            "the original cover is still read back from the relay URL"
        );
    }

    #[test]
    fn a_cover_without_viaproxy_keeps_the_7091_url() {
        let url = cover_url_for("http://192.168.1.50:7091", "https://cdn/a.jpg", "x", None);
        assert!(url.starts_with("http://192.168.1.50:7091/cors-proxy?url="));
        assert!(!url.contains("viaproxy"));
    }

    fn item(cover: Option<&str>) -> crate::remote::BrowseResultItem {
        crate::remote::BrowseResultItem {
            coverurl: cover.map(str::to_string),
            thumbnail: cover.map(str::to_string),
            ..Default::default()
        }
    }

    /// Station logos and custom stream covers in browse answers go through the relay; a cover
    /// already ours is kept, and an item without one stays without.
    #[test]
    fn browse_item_covers_go_through_the_relay() {
        let base = "http://192.168.1.50:7091";
        let logo = "http://cdn-profiles.tunein.com/s6707/images/logoq.png";
        let custom = "http://192.168.1.50:7091/audio/cfg/radios/coverurl/abc?v=1";
        let signed = proxied_cover_url(base, "https://cdn/a.jpg", "x");
        let mut items = vec![
            item(Some(logo)),
            item(Some(custom)),
            item(Some(&signed)),
            item(Some("")),
            item(None),
        ];
        proxy_item_covers(&mut items, base);
        assert_eq!(
            items[0].coverurl.as_deref(),
            Some(&*proxied_cover_url(base, logo, "x"))
        );
        assert_eq!(items[0].thumbnail, items[0].coverurl);
        assert_eq!(
            items[1].coverurl.as_deref(),
            Some(&*proxied_cover_url(base, custom, "x"))
        );
        assert_eq!(items[2].coverurl.as_deref(), Some(&*signed));
        assert_eq!(items[3].coverurl.as_deref(), Some(""));
        assert_eq!(items[4].coverurl, None);
        assert_eq!(
            crate::qobuz::unproxied_cover(items[0].coverurl.as_ref().unwrap()),
            logo
        );
    }

    #[test]
    fn search_covers_go_through_the_relay() {
        use crate::remote::{GlobalSearchCategory, GlobalSearchResultBody};
        let base = "http://192.168.1.50:7091";
        let logo = "http://cdn-profiles.tunein.com/s6707/images/logoq.png";
        let mut body = GlobalSearchResultBody::empty();
        let category = || GlobalSearchCategory {
            caption: String::new(),
            count: 1,
            items: vec![item(Some(logo))],
            link: String::new(),
            total_items: 1,
        };
        let inner = body.result.as_mut().unwrap();
        inner.station = Some(category());
        inner.custom = Some(category());
        proxy_search_covers(&mut body, base);
        let inner = body.result.unwrap();
        for category in [inner.station.unwrap(), inner.custom.unwrap()] {
            assert_eq!(
                category.items[0].coverurl.as_deref(),
                Some(&*proxied_cover_url(base, logo, "x"))
            );
        }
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
