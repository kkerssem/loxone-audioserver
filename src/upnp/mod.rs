//! UPnP MediaRenderer client: the speakers' own renderers (KEF LSX, LS60, Naim Mu-so,
//! Beoplay M3) play a stream URL we hand them (`SetAVTransportURI` + `Play`) and report their
//! transport state. See [docs/speakers/README.md](../../docs/speakers/README.md), "UPnP
//! renderers".
//!
//! - [`Renderer`]: the control URLs of one renderer and its SOAP calls.
//! - [`ssdp`]: finding a speaker's renderer on the LAN (its port changes; only the LSX has a
//!   fixed one).
//! - Small XML helpers: the renderers answer plain SOAP, so no XML crate is needed.

pub mod ssdp;
pub mod stream;

use std::time::Duration;

use anyhow::{anyhow, bail, Result};

use crate::player_state::Mode;

/// One UPnP request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

const AV_TRANSPORT: &str = "AVTransport";
const RENDERING_CONTROL: &str = "RenderingControl";
const CONNECTION_MANAGER: &str = "ConnectionManager";

/// A service of a renderer: where to send its SOAP calls, and its versioned type
/// (`urn:schemas-upnp-org:service:AVTransport:2`), which the `SOAPACTION` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    pub control_url: String,
    pub service_type: String,
}

/// The control URLs of one MediaRenderer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renderer {
    pub av_transport: Service,
    pub rendering_control: Option<Service>,
    pub connection_manager: Option<Service>,
}

impl Renderer {
    /// A renderer at fixed paths, version 1 services (the KEF LSX: `:8080/AVTransport/ctrl`).
    pub fn fixed_v1(base: &str) -> Self {
        let service = |name: &str| Service {
            control_url: format!("{}/{name}/ctrl", base.trim_end_matches('/')),
            service_type: format!("urn:schemas-upnp-org:service:{name}:1"),
        };
        Self {
            av_transport: service(AV_TRANSPORT),
            rendering_control: Some(service(RENDERING_CONTROL)),
            connection_manager: Some(service(CONNECTION_MANAGER)),
        }
    }

    /// The renderer described at `location` (its device description `xml`); `None` without an
    /// AVTransport service.
    pub fn from_description(location: &str, xml: &str) -> Option<Self> {
        let services = services(xml)
            .into_iter()
            .map(|(service_type, control)| Service {
                control_url: join_url(location, &control),
                service_type,
            })
            .collect::<Vec<_>>();
        let find = |name: &str| {
            services
                .iter()
                .find(|s| service_name(&s.service_type) == Some(name))
                .cloned()
        };
        Some(Self {
            av_transport: find(AV_TRANSPORT)?,
            rendering_control: find(RENDERING_CONTROL),
            connection_manager: find(CONNECTION_MANAGER),
        })
    }

    /// An AVTransport action on instance 0; the response body.
    pub async fn av(&self, http: &reqwest::Client, action: &str, args: &str) -> Result<String> {
        soap(http, &self.av_transport, action, args).await
    }

    /// `GetTransportInfo` → `CurrentTransportState` (`PLAYING`, `STOPPED`, …).
    pub async fn transport_state(&self, http: &reqwest::Client) -> Result<String> {
        let body = self.av(http, "GetTransportInfo", "").await?;
        Ok(xml_field(&body, "CurrentTransportState").unwrap_or_default())
    }
}

/// A SOAP call on `service`, instance 0. A failed call carries the renderer's
/// `errorDescription` (e.g. "Illegal MIME-type").
pub async fn soap(
    http: &reqwest::Client,
    service: &Service,
    action: &str,
    args: &str,
) -> Result<String> {
    let response = http
        .post(&service.control_url)
        .header("Content-Type", "text/xml; charset=\"utf-8\"")
        .header(
            "SOAPACTION",
            format!("\"{}#{action}\"", service.service_type),
        )
        .body(soap_envelope(&service.service_type, action, args))
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                anyhow!("upnp {action}: timed out")
            } else {
                anyhow!("upnp {action}: {e}")
            }
        })?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let reason = xml_field(&body, "errorDescription").unwrap_or_default();
        bail!("upnp {action}: http {status} {reason}");
    }
    Ok(body)
}

pub fn soap_envelope(service_type: &str, action: &str, args: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service_type}\"><InstanceID>0</InstanceID>{args}</u:{action}>\
         </s:Body></s:Envelope>"
    )
}

/// DIDL-Lite description of a live stream (`audioBroadcast`); renderers report its title back.
pub fn didl(title: &str, cover_url: &str, url: &str, content_type: &str) -> String {
    let cover = if cover_url.is_empty() {
        String::new()
    } else {
        format!(
            "<upnp:albumArtURI>{}</upnp:albumArtURI>",
            xml_escape(cover_url)
        )
    };
    let mime = if content_type.is_empty() {
        "audio/mpeg"
    } else {
        content_type
    };
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"1\" parentID=\"0\" restricted=\"1\"><dc:title>{}</dc:title>{cover}\
         <upnp:class>object.item.audioItem.audioBroadcast</upnp:class>\
         <res protocolInfo=\"http-get:*:{}:*\">{}</res></item></DIDL-Lite>",
        xml_escape(title),
        xml_escape(mime),
        xml_escape(url)
    )
}

/// Player mode for a UPnP transport state. A stream we started reads as paused once stopped
/// (pause stops live radio), so the zone keeps showing it and play restarts it.
pub fn transport_mode(state: &str, ours: bool) -> Option<Mode> {
    match state {
        "PLAYING" | "TRANSITIONING" => Some(Mode::Play),
        "PAUSED_PLAYBACK" => Some(Mode::Pause),
        "STOPPED" if ours => Some(Mode::Pause),
        _ => None,
    }
}

/// `h:mm:ss` → seconds.
pub fn hms_seconds(time: &str) -> Option<i64> {
    let mut seconds = 0i64;
    for part in time.split('.').next()?.split(':') {
        seconds = seconds * 60 + part.trim().parse::<i64>().ok()?;
    }
    Some(seconds)
}

/// Text of the first `<tag …>…</tag>` element (attributes allowed), unescaped.
pub fn xml_field(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let mut from = 0;
    while let Some(found) = xml[from..].find(&open) {
        let start = from + found;
        let after = &xml[start + open.len()..];
        // `<tag>` or `<tag attr…>`, not `<tagOther>`.
        if after.starts_with('>') || after.starts_with(' ') {
            let body_start = start + open.len() + after.find('>')? + 1;
            let end = xml[body_start..].find(&format!("</{tag}>"))?;
            return Some(xml_unescape(&xml[body_start..body_start + end]));
        }
        from = start + open.len();
    }
    None
}

pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `(serviceType, controlURL)` of each `<service>` in a device description.
fn services(xml: &str) -> Vec<(String, String)> {
    xml.split("<service>")
        .skip(1)
        .filter_map(|block| {
            let block = block.split("</service>").next()?;
            Some((
                xml_field(block, "serviceType")?.trim().to_string(),
                xml_field(block, "controlURL")?.trim().to_string(),
            ))
        })
        .collect()
}

/// `AVTransport` from `urn:schemas-upnp-org:service:AVTransport:2`.
fn service_name(service_type: &str) -> Option<&str> {
    service_type
        .strip_prefix("urn:schemas-upnp-org:service:")?
        .split(':')
        .next()
}

/// A control URL from a description at `location`: absolute, host-relative (`/Control/…`) or
/// relative to the description's directory.
fn join_url(location: &str, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        return path.to_string();
    }
    let origin_end = location
        .find("://")
        .and_then(|scheme| location[scheme + 3..].find('/').map(|p| scheme + 3 + p))
        .unwrap_or(location.len());
    if path.starts_with('/') {
        format!("{}{path}", &location[..origin_end])
    } else {
        let dir_end = location
            .rfind('/')
            .filter(|&i| i >= origin_end)
            .unwrap_or(origin_end);
        format!("{}/{path}", &location[..dir_end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/speakers/upnp/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn renderers_are_read_from_their_descriptions() {
        // GUPnP / Rygel (LS60, Mu-so): version 2 services on a changing port.
        let ls60 = Renderer::from_description(
            "http://10.0.0.22:16500/00000000-0000-4000-8000-000000000004.xml",
            &fixture("ls60-wireless.description.xml"),
        )
        .unwrap();
        assert_eq!(
            ls60.av_transport,
            Service {
                control_url: "http://10.0.0.22:16500/Control/LibRygelRenderer/RygelAVTransport"
                    .into(),
                service_type: "urn:schemas-upnp-org:service:AVTransport:2".into(),
            }
        );
        assert!(ls60.rendering_control.is_some() && ls60.connection_manager.is_some());

        let m3 = Renderer::from_description(
            "http://10.0.0.21:50998/x.xml",
            &fixture("beoplay-m3.description.xml"),
        )
        .unwrap();
        assert_eq!(
            m3.av_transport.control_url,
            "http://10.0.0.21:50998/Control/Beo_ASE/AVTransport"
        );

        // The LSX's description matches the fixed version 1 paths used for it.
        let lsx = Renderer::from_description(
            "http://10.0.0.20:8080/description.xml",
            &fixture("kef-lsx.description.xml"),
        )
        .unwrap();
        assert_eq!(lsx, Renderer::fixed_v1("http://10.0.0.20:8080"));

        assert_eq!(
            Renderer::from_description("http://x/d.xml", "<root/>"),
            None
        );
    }

    #[test]
    fn control_urls_resolve_against_the_description() {
        let loc = "http://10.0.0.1:8080/dev/description.xml";
        assert_eq!(join_url(loc, "/ctrl"), "http://10.0.0.1:8080/ctrl");
        assert_eq!(join_url(loc, "ctrl"), "http://10.0.0.1:8080/dev/ctrl");
        assert_eq!(join_url(loc, "http://10.0.0.9/c"), "http://10.0.0.9/c");
        assert_eq!(
            join_url("http://10.0.0.1:8080", "ctrl"),
            "http://10.0.0.1:8080/ctrl"
        );
    }

    #[test]
    fn envelopes_name_the_service_version() {
        let body = soap_envelope(
            "urn:schemas-upnp-org:service:AVTransport:2",
            "Play",
            "<Speed>1</Speed>",
        );
        assert!(body.contains(
            "<u:Play xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:2\"><InstanceID>0</InstanceID><Speed>1</Speed></u:Play>"
        ));
    }

    #[test]
    fn xml_fields_and_escaping() {
        let xml = "<a><TrackMetaData>&lt;b&gt;x&amp;y&lt;/b&gt;</TrackMetaData>\
                   <TrackMetaDataExtra>no</TrackMetaDataExtra><t attr=\"1\">v</t></a>";
        assert_eq!(xml_field(xml, "TrackMetaData").unwrap(), "<b>x&y</b>");
        assert_eq!(xml_field(xml, "t").as_deref(), Some("v"));
        assert_eq!(xml_field(xml, "missing"), None);
        assert_eq!(xml_escape("a&<b>\"'"), "a&amp;&lt;b&gt;&quot;&apos;");
        assert_eq!(xml_unescape(&xml_escape("a&<b>")), "a&<b>");
        // A tag that prefixes another (`Track` / `TrackURI`) only matches itself.
        assert_eq!(
            xml_field("<Track>1</Track><TrackURI>u</TrackURI>", "Track").as_deref(),
            Some("1")
        );
        assert_eq!(xml_field("<TrackURI>u</TrackURI>", "Track"), None);
        // A real GetPositionInfo answer (KEF LSX): metadata nested as escaped DIDL.
        let body = include_str!("../../tests/fixtures/speakers/lsx_upnp_position_playing.xml");
        let meta = xml_field(body, "TrackMetaData").unwrap();
        assert_eq!(
            xml_field(&meta, "dc:title").as_deref(),
            Some("Radio 2 & more")
        );
        assert_eq!(xml_field(body, "RelTime").as_deref(), Some("0:00:05"));
    }

    #[test]
    fn didl_describes_a_live_stream() {
        let d = didl(
            "Radio 2 & more",
            "http://c/x.jpg",
            "http://s/live",
            "audio/aac",
        );
        assert!(d.contains("<dc:title>Radio 2 &amp; more</dc:title>"));
        assert!(d.contains("<upnp:albumArtURI>http://c/x.jpg</upnp:albumArtURI>"));
        assert!(d.contains("protocolInfo=\"http-get:*:audio/aac:*\""));
        assert!(didl("t", "", "u", "").contains("http-get:*:audio/mpeg:*"));
        let d = didl("t", "", "http://example.org/live?x=1&y=2", "audio/aac");
        assert!(d.contains(">http://example.org/live?x=1&amp;y=2</res>"));
        assert!(d.contains("audioBroadcast"));
    }

    #[test]
    fn transport_states_map_to_modes() {
        assert_eq!(transport_mode("PLAYING", false), Some(Mode::Play));
        assert_eq!(transport_mode("TRANSITIONING", true), Some(Mode::Play));
        assert_eq!(transport_mode("PAUSED_PLAYBACK", false), Some(Mode::Pause));
        assert_eq!(transport_mode("STOPPED", true), Some(Mode::Pause));
        assert_eq!(transport_mode("STOPPED", false), None);
        assert_eq!(transport_mode("NO_MEDIA_PRESENT", true), None);
        assert_eq!(hms_seconds("0:01:05"), Some(65));
        assert_eq!(hms_seconds("1:00:00.500"), Some(3600));
        assert_eq!(hms_seconds("NOT_IMPLEMENTED"), None);
    }
}
