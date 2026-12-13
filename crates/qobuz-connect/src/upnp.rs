//! UPnP/DLNA MediaRenderer control: device description, SOAP actions, DIDL-Lite.
//!
//! Port of `backends/dlna/client.py` and `_build_didl` in qobuz-proxy.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use tracing::{debug, warn};
use url::Url;

const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport:1";
const RENDERING_CONTROL: &str = "urn:schemas-upnp-org:service:RenderingControl:1";
/// Time limit for a read-only query (`Get*`). The player polls every second
/// and must not hang on a renderer that went away.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// A read-only action: asked once with a short time limit. The next poll asks
/// again anyway; commands that change state are retried once instead.
fn is_query(action: &str) -> bool {
    action.starts_with("Get")
}

/// A renderer found by its description URL (e.g. `http://ip:8080/description.xml`).
#[derive(Debug, Clone)]
pub struct Renderer {
    pub friendly_name: String,
    /// Manufacturer and model from the description, e.g. "KEF LSX".
    pub model: String,
    pub av_transport: Url,
    pub rendering_control: Option<Url>,
    http: reqwest::Client,
}

/// `GetTransportInfo` → `CurrentTransportState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportState {
    Playing,
    Paused,
    Stopped,
    Transitioning,
    NoMedia,
    Other,
}

impl TransportState {
    fn parse(s: &str) -> Self {
        match s {
            "PLAYING" => Self::Playing,
            "PAUSED_PLAYBACK" | "PAUSED_RECORDING" => Self::Paused,
            "STOPPED" => Self::Stopped,
            "TRANSITIONING" => Self::Transitioning,
            "NO_MEDIA_PRESENT" => Self::NoMedia,
            _ => Self::Other,
        }
    }
}

/// A UPnP boolean: 1/0, true/false, yes/no.
fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// "Manufacturer Model" from a device description, without repeating the
/// manufacturer when the model name already starts with it.
pub fn parse_model(xml: &str) -> String {
    let Ok(doc) = roxmltree::Document::parse(xml) else {
        return String::new();
    };
    let Some(device) = doc.descendants().find(|n| n.tag_name().name() == "device") else {
        return String::new();
    };
    let text = |name: &str| {
        device
            .children()
            .find(|c| c.tag_name().name() == name)
            .and_then(|c| c.text())
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let (maker, model) = (text("manufacturer"), text("modelName"));
    if maker.is_empty() || model.to_lowercase().starts_with(&maker.to_lowercase()) {
        model
    } else if model.is_empty() {
        maker
    } else {
        format!("{maker} {model}")
    }
}

/// Service control URLs from a device description.
pub fn parse_description(xml: &str, description_url: &Url) -> Result<(String, Url, Option<Url>)> {
    let doc = roxmltree::Document::parse(xml).context("device description is not XML")?;
    let text = |n: roxmltree::Node, name: &str| {
        n.children()
            .find(|c| c.tag_name().name() == name)
            .and_then(|c| c.text())
            .map(str::trim)
            .map(str::to_string)
    };
    let root = doc.root_element();
    let base = text(root, "URLBase")
        .and_then(|b| Url::parse(&b).ok())
        .unwrap_or_else(|| description_url.clone());
    let device = root
        .descendants()
        .find(|n| n.tag_name().name() == "device")
        .context("no <device> in description")?;
    let name = text(device, "friendlyName").unwrap_or_default();
    let mut av = None;
    let mut rc = None;
    for svc in root
        .descendants()
        .filter(|n| n.tag_name().name() == "service")
    {
        let (Some(ty), Some(ctrl)) = (text(svc, "serviceType"), text(svc, "controlURL")) else {
            continue;
        };
        let url = base.join(&ctrl)?;
        if ty.starts_with("urn:schemas-upnp-org:service:AVTransport:") && av.is_none() {
            av = Some(url);
        } else if ty.starts_with("urn:schemas-upnp-org:service:RenderingControl:") && rc.is_none() {
            rc = Some(url);
        }
    }
    Ok((name, av.context("renderer has no AVTransport service")?, rc))
}

pub fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c => o.push(c),
        }
    }
    o
}

/// Single-line SOAP envelope (the layout Sonos and SoCo use; others accept it).
pub fn soap_envelope(service: &str, action: &str, args: &[(&str, &str)]) -> String {
    let args: String = args
        .iter()
        .map(|(k, v)| format!("<{k}>{}</{k}>", xml_escape(v)))
        .collect();
    format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{args}</u:{action}></s:Body></s:Envelope>"
    )
}

/// First element with this local name in a SOAP response.
pub fn xml_value(xml: &str, name: &str) -> Option<String> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    doc.descendants()
        .find(|n| n.tag_name().name() == name)
        .map(|n| n.text().unwrap_or("").to_string())
}

/// `H:MM:SS` → ms. `None` for `NOT_IMPLEMENTED` and other junk.
pub fn parse_time(s: &str) -> Option<u32> {
    let mut p = s.trim().split(':');
    let (h, m, sec) = (p.next()?, p.next()?, p.next()?);
    if p.next().is_some() {
        return None;
    }
    let total = h.parse::<f64>().ok()? * 3600.0
        + m.parse::<f64>().ok()? * 60.0
        + sec.parse::<f64>().ok()?;
    Some((total * 1000.0) as u32)
}

pub fn format_time(ms: u32) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
}

/// What goes into the DIDL-Lite item.
#[derive(Debug, Clone, Default)]
pub struct DidlTrack<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: &'a str,
    pub art_url: &'a str,
    pub duration_ms: u32,
    pub mime: &'a str,
    pub sample_rate: u32,
    pub bit_depth: u32,
}

pub fn didl(url: &str, t: &DidlTrack<'_>) -> String {
    let e = xml_escape;
    let mut item = format!(
        "<dc:title>{}</dc:title><dc:creator>{}</dc:creator><upnp:artist>{}</upnp:artist>\
         <upnp:album>{}</upnp:album><upnp:class>object.item.audioItem.musicTrack</upnp:class>",
        e(t.title),
        e(t.artist),
        e(t.artist),
        e(t.album)
    );
    if !t.art_url.is_empty() {
        item.push_str(&format!(
            "<upnp:albumArtURI>{}</upnp:albumArtURI>",
            e(t.art_url)
        ));
    }
    // Declare byte-range support: without DLNA.ORG_OP some renderers treat the
    // stream as live and refuse Pause/Seek.
    let mut res = format!(
        "<res protocolInfo=\"http-get:*:{}:DLNA.ORG_OP=01\"",
        e(t.mime)
    );
    if t.duration_ms > 0 {
        let s = t.duration_ms / 1000;
        res.push_str(&format!(
            " duration=\"{}:{:02}:{:02}\"",
            s / 3600,
            (s % 3600) / 60,
            s % 60
        ));
    }
    if t.sample_rate > 0 {
        res.push_str(&format!(" sampleFrequency=\"{}\"", t.sample_rate));
    }
    if t.bit_depth > 0 {
        res.push_str(&format!(" bitsPerSample=\"{}\"", t.bit_depth));
    }
    format!(
        "<DIDL-Lite xmlns=\"urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/\" \
         xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
         xmlns:upnp=\"urn:schemas-upnp-org:metadata-1-0/upnp/\">\
         <item id=\"1\" parentID=\"0\" restricted=\"1\">{item}{res}>{}</res></item></DIDL-Lite>",
        e(url)
    )
}

impl Renderer {
    pub async fn from_description(description_url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()?;
        let url = Url::parse(description_url)?;
        let xml = http
            .get(url.clone())
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let (friendly_name, av_transport, rendering_control) = parse_description(&xml, &url)?;
        Ok(Self {
            friendly_name,
            model: parse_model(&xml),
            av_transport,
            rendering_control,
            http,
        })
    }

    /// A renderer at `base` that is never asked for its description.
    #[cfg(test)]
    pub fn for_test(base: &str) -> Self {
        let base = Url::parse(base).unwrap();
        Self {
            friendly_name: "Test Renderer".into(),
            model: "Test Model".into(),
            av_transport: base.join("/AVTransport/ctrl").unwrap(),
            rendering_control: Some(base.join("/RenderingControl/ctrl").unwrap()),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(1))
                .build()
                .unwrap(),
        }
    }

    /// The renderer's host (and port), from its control URL.
    pub fn address(&self) -> String {
        match (self.av_transport.host_str(), self.av_transport.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_string(),
            _ => String::new(),
        }
    }

    async fn soap(
        &self,
        url: &Url,
        service: &str,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<String> {
        let body = soap_envelope(service, action, args);
        let query = is_query(action);
        let attempts = if query { 1 } else { 2 };
        let mut last = None;
        for attempt in 0..attempts {
            let mut req = self
                .http
                .post(url.clone())
                .header("Content-Type", "text/xml; charset=\"utf-8\"")
                .header("SOAPAction", format!("\"{service}#{action}\""))
                .body(body.clone());
            if query {
                req = req.timeout(QUERY_TIMEOUT);
            }
            let r = req.send().await;
            match r {
                Ok(resp) if resp.status().is_success() => return Ok(resp.text().await?),
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    let code = xml_value(&text, "errorCode").unwrap_or_default();
                    let desc = xml_value(&text, "errorDescription").unwrap_or_default();
                    // 401 invalid action, 602 not implemented: retrying will not help.
                    if code == "401" || code == "602" {
                        bail!("{action}: upnp error {code} {desc}");
                    }
                    last = Some(anyhow::anyhow!(
                        "{action}: HTTP {status} upnp {code} {desc}"
                    ));
                }
                Err(e) => last = Some(e.into()),
            }
            if attempt + 1 < attempts {
                debug!(action, "soap retry");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("{action} failed")))
    }

    async fn av(&self, action: &str, args: &[(&str, &str)]) -> Result<String> {
        let mut all = vec![("InstanceID", "0")];
        all.extend_from_slice(args);
        self.soap(&self.av_transport, AV_TRANSPORT, action, &all)
            .await
    }

    pub async fn set_uri(&self, url: &str, metadata: &str) -> Result<()> {
        self.av(
            "SetAVTransportURI",
            &[("CurrentURI", url), ("CurrentURIMetaData", metadata)],
        )
        .await
        .map(drop)
    }

    pub async fn play(&self) -> Result<()> {
        self.av("Play", &[("Speed", "1")]).await.map(drop)
    }

    pub async fn pause(&self) -> Result<()> {
        self.av("Pause", &[]).await.map(drop)
    }

    pub async fn stop(&self) -> Result<()> {
        self.av("Stop", &[]).await.map(drop)
    }

    pub async fn seek(&self, ms: u32) -> Result<()> {
        self.av(
            "Seek",
            &[("Unit", "REL_TIME"), ("Target", &format_time(ms))],
        )
        .await
        .map(drop)
    }

    pub async fn transport_state(&self) -> Result<TransportState> {
        let x = self.av("GetTransportInfo", &[]).await?;
        Ok(TransportState::parse(
            &xml_value(&x, "CurrentTransportState").unwrap_or_default(),
        ))
    }

    /// Position in ms, `None` when the renderer does not say.
    pub async fn position(&self) -> Result<Option<u32>> {
        let x = self.av("GetPositionInfo", &[]).await?;
        Ok(xml_value(&x, "RelTime").and_then(|t| parse_time(&t)))
    }

    pub async fn volume(&self) -> Result<Option<u32>> {
        let Some(rc) = &self.rendering_control else {
            return Ok(None);
        };
        let x = self
            .soap(
                rc,
                RENDERING_CONTROL,
                "GetVolume",
                &[("InstanceID", "0"), ("Channel", "Master")],
            )
            .await?;
        Ok(xml_value(&x, "CurrentVolume").and_then(|v| v.trim().parse().ok()))
    }

    /// `None` when the renderer has no RenderingControl or does not say.
    pub async fn muted(&self) -> Result<Option<bool>> {
        let Some(rc) = &self.rendering_control else {
            return Ok(None);
        };
        let x = self
            .soap(
                rc,
                RENDERING_CONTROL,
                "GetMute",
                &[("InstanceID", "0"), ("Channel", "Master")],
            )
            .await?;
        Ok(xml_value(&x, "CurrentMute").and_then(|v| parse_bool(&v)))
    }

    pub async fn set_mute(&self, mute: bool) -> Result<()> {
        let Some(rc) = &self.rendering_control else {
            anyhow::bail!("renderer has no RenderingControl");
        };
        self.soap(
            rc,
            RENDERING_CONTROL,
            "SetMute",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredMute", if mute { "1" } else { "0" }),
            ],
        )
        .await
        .map(drop)
    }

    pub async fn set_volume(&self, v: u32) -> Result<()> {
        let Some(rc) = &self.rendering_control else {
            warn!("renderer has no RenderingControl, volume ignored");
            return Ok(());
        };
        let v = v.min(100).to_string();
        self.soap(
            rc,
            RENDERING_CONTROL,
            "SetVolume",
            &[
                ("InstanceID", "0"),
                ("Channel", "Master"),
                ("DesiredVolume", &v),
            ],
        )
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LSX: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
 <specVersion><major>1</major><minor>0</minor></specVersion>
 <device>
  <deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
  <friendlyName>Office LSX</friendlyName>
  <serviceList>
   <service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
    <controlURL>/RenderingControl/ctrl</controlURL></service>
   <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
    <controlURL>/AVTransport/ctrl</controlURL></service>
  </serviceList>
 </device>
</root>"#;

    #[test]
    fn only_get_actions_are_queries() {
        for a in [
            "GetTransportInfo",
            "GetPositionInfo",
            "GetVolume",
            "GetMute",
        ] {
            assert!(is_query(a), "{a}");
        }
        for a in [
            "Play",
            "Pause",
            "Stop",
            "Seek",
            "SetAVTransportURI",
            "SetVolume",
            "SetMute",
        ] {
            assert!(!is_query(a), "{a}");
        }
    }

    #[test]
    fn upnp_bools() {
        assert_eq!(parse_bool("1"), Some(true));
        assert_eq!(parse_bool(" True "), Some(true));
        assert_eq!(parse_bool("0"), Some(false));
        assert_eq!(parse_bool("no"), Some(false));
        assert_eq!(parse_bool(""), None);
    }

    #[test]
    fn model_from_description() {
        let with = |maker: &str, model: &str| {
            LSX.replace(
                "<friendlyName>",
                &format!(
                    "<manufacturer>{maker}</manufacturer><modelName>{model}</modelName><friendlyName>"
                ),
            )
        };
        assert_eq!(parse_model(&with("KEF", "SP3994")), "KEF SP3994");
        assert_eq!(parse_model(&with("Sonos", "Sonos One")), "Sonos One");
        assert_eq!(parse_model(&with("", "Box")), "Box");
        assert_eq!(parse_model(&with("Acme", "")), "Acme");
        assert_eq!(parse_model(LSX), "");
        assert_eq!(parse_model("not xml"), "");
    }

    #[test]
    fn description_resolves_control_urls() {
        let base = Url::parse("http://192.168.10.211:8080/description.xml").unwrap();
        let (name, av, rc) = parse_description(LSX, &base).unwrap();
        assert_eq!(name, "Office LSX");
        assert_eq!(av.as_str(), "http://192.168.10.211:8080/AVTransport/ctrl");
        assert_eq!(
            rc.unwrap().as_str(),
            "http://192.168.10.211:8080/RenderingControl/ctrl"
        );
    }

    #[test]
    fn description_honours_urlbase_and_relative_paths() {
        let xml = LSX
            .replace(
                "<specVersion>",
                "<URLBase>http://10.0.0.2:49152/dev/</URLBase><specVersion>",
            )
            .replace("/AVTransport/ctrl", "avt");
        let base = Url::parse("http://10.0.0.2:1400/x.xml").unwrap();
        let (_, av, _) = parse_description(&xml, &base).unwrap();
        assert_eq!(av.as_str(), "http://10.0.0.2:49152/dev/avt");
    }

    #[test]
    fn description_without_avtransport_fails() {
        let xml = LSX.replace("AVTransport:1", "Other:1");
        let base = Url::parse("http://h/d.xml").unwrap();
        assert!(parse_description(&xml, &base).is_err());
    }

    #[test]
    fn envelope_escapes_arguments() {
        let e = soap_envelope(
            AV_TRANSPORT,
            "SetAVTransportURI",
            &[("CurrentURI", "a&b<c>")],
        );
        assert!(e.contains("<CurrentURI>a&amp;b&lt;c&gt;</CurrentURI>"));
        assert!(e.contains(
            "<u:SetAVTransportURI xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\">"
        ));
        assert!(!e.contains('\n'));
    }

    #[test]
    fn didl_is_well_formed_and_escaped() {
        let d = didl(
            "http://10.0.0.5:7120/audio/1.flac",
            &DidlTrack {
                title: "Rock & Roll",
                artist: "A <B>",
                album: "C \"D\"",
                art_url: "https://img/x.jpg?a=1&b=2",
                duration_ms: 3_725_000,
                mime: "audio/flac",
                sample_rate: 96_000,
                bit_depth: 24,
            },
        );
        let doc = roxmltree::Document::parse(&d).unwrap();
        let get = |n: &str| {
            doc.descendants()
                .find(|x| x.tag_name().name() == n)
                .unwrap()
        };
        assert_eq!(get("title").text(), Some("Rock & Roll"));
        assert_eq!(get("artist").text(), Some("A <B>"));
        assert_eq!(get("albumArtURI").text(), Some("https://img/x.jpg?a=1&b=2"));
        let res = get("res");
        assert_eq!(res.attribute("duration"), Some("1:02:05"));
        assert_eq!(res.attribute("sampleFrequency"), Some("96000"));
        assert_eq!(
            res.attribute("protocolInfo"),
            Some("http-get:*:audio/flac:DLNA.ORG_OP=01")
        );
        assert_eq!(res.text(), Some("http://10.0.0.5:7120/audio/1.flac"));
    }

    #[test]
    fn time_parsing() {
        assert_eq!(parse_time("0:03:25"), Some(205_000));
        assert_eq!(parse_time("01:00:00.500"), Some(3_600_500));
        assert_eq!(parse_time("NOT_IMPLEMENTED"), None);
        assert_eq!(format_time(205_999), "00:03:25");
    }

    #[test]
    fn soap_response_values() {
        let x = r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
            <u:GetTransportInfoResponse xmlns:u="urn:schemas-upnp-org:service:AVTransport:1">
            <CurrentTransportState>PAUSED_PLAYBACK</CurrentTransportState>
            </u:GetTransportInfoResponse></s:Body></s:Envelope>"#;
        let v = xml_value(x, "CurrentTransportState").unwrap();
        assert_eq!(TransportState::parse(&v), TransportState::Paused);
    }
}
