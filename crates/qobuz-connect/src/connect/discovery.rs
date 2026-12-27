//! How the Qobuz app finds and selects us: an mDNS `_qobuz-connect._tcp`
//! announcement and three HTTP endpoints under `/streamcore`. Port of
//! `connect/discovery.py` in qobuz-proxy.

use std::net::IpAddr;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::watch;
use tracing::{info, warn};

use super::{ConnectTokens, Device};
use crate::qobuz::APP_ID;

pub const SERVICE_TYPE: &str = "_qobuz-connect._tcp.local.";

/// Qobuz Connect SDK version we announce, not our own version. The macOS
/// desktop app (seen in 8.3.0) skips speakers that announce less than 0.9.5.
const SDK_VERSION: &str = "1.0.1";

/// Display string the app expects in `get-display-info`.
pub fn quality_display(format_id: u32) -> &'static str {
    match format_id {
        5 => "MP3",
        6 => "LOSSLESS",
        7 => "HIRES_L1",
        _ => "HIRES_L3",
    }
}

/// mDNS instance names: no spaces, only `[A-Za-z0-9_-]`, no doubled or
/// edge hyphens. The display name goes in the `Name` TXT record unchanged.
pub fn sanitize_service_name(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut out = String::with_capacity(mapped.len());
    for c in mapped.chars() {
        if !(c == '-' && out.ends_with('-')) {
            out.push(c);
        }
    }
    out.trim_matches('-').to_string()
}

#[derive(Clone)]
pub struct Discovery {
    pub device: Arc<Device>,
    pub tokens: watch::Sender<Option<ConnectTokens>>,
}

#[derive(Debug, Deserialize)]
struct JwtQconnect {
    jwt: String,
    exp: u64,
    endpoint: String,
}

#[derive(Debug, Deserialize)]
struct ConnectRequest {
    session_id: String,
    jwt_qconnect: Option<JwtQconnect>,
}

impl Discovery {
    pub fn router(self) -> Router {
        Router::new()
            .route("/streamcore/get-display-info", get(display_info))
            .route("/streamcore/get-connect-info", get(connect_info))
            .route("/streamcore/connect-to-qconnect", post(connect))
            .with_state(self)
    }
}

async fn display_info(State(d): State<Discovery>) -> Json<serde_json::Value> {
    Json(json!({
        "type": d.device.device_type.name(),
        "friendly_name": d.device.name,
        "model_display_name": "qobuz-connect-rs",
        "brand_display_name": "qobuz-connect-rs",
        "serial_number": d.device.uuid.to_string(),
        "max_audio_quality": quality_display(d.device.max_quality),
    }))
}

async fn connect_info(State(d): State<Discovery>) -> Json<serde_json::Value> {
    let session = d
        .tokens
        .borrow()
        .as_ref()
        .map(|t| t.session_id.clone())
        .unwrap_or_default();
    Json(json!({ "current_session_id": session, "app_id": APP_ID }))
}

async fn connect(State(d): State<Discovery>, body: axum::body::Bytes) -> Response {
    let req: ConnectRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "bad connect-to-qconnect body");
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid request"})),
            )
                .into_response();
        }
    };
    let Some(ws) = req
        .jwt_qconnect
        .filter(|w| !w.jwt.is_empty() && !w.endpoint.is_empty())
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid tokens"})),
        )
            .into_response();
    };
    if uuid::Uuid::parse_str(&req.session_id).is_err() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid session"})),
        )
            .into_response();
    }
    info!(
        session = %req.session_id.get(..8).unwrap_or(""),
        "qobuz app selected this speaker"
    );
    // Every send wakes the session task, also with the same tokens: a repeat
    // selection must still re-request activation.
    d.tokens.send_replace(Some(ConnectTokens {
        session_id: req.session_id,
        jwt: ws.jwt,
        exp: ws.exp,
        endpoint: ws.endpoint,
    }));
    Json(json!({})).into_response()
}

/// The speaker's mDNS record, announced while this lives.
pub struct Announcement {
    daemon: ServiceDaemon,
    fullname: String,
}

impl Announcement {
    /// Sends the goodbye so the app drops the speaker at once, then stops
    /// the daemon. Waits at most a second for each.
    pub fn withdraw(self) {
        let wait = std::time::Duration::from_secs(1);
        match self.daemon.unregister(&self.fullname) {
            Ok(rx) => {
                if rx.recv_timeout(wait).is_err() {
                    warn!("mdns goodbye not confirmed");
                }
            }
            Err(e) => warn!(error = %e, "mdns unregister failed"),
        }
        if let Ok(rx) = self.daemon.shutdown() {
            rx.recv_timeout(wait).ok();
        }
        info!("mdns service withdrawn");
    }
}

/// Registers the speaker on the LAN. Keep the result alive while announcing.
pub fn announce(device: &Device, ip: IpAddr, port: u16) -> anyhow::Result<Announcement> {
    let daemon = ServiceDaemon::new()?;
    // Only the interface we advertise: joining every bridge/VPN interface
    // can leave the LAN one out.
    daemon.disable_interface(mdns_sd::IfKind::All)?;
    daemon.enable_interface(mdns_sd::IfKind::Addr(ip))?;
    let instance = sanitize_service_name(&device.name);
    let host = format!("{instance}.local.");
    let uuid = device.uuid.to_string();
    let props = [
        ("path", "/streamcore"),
        ("type", device.device_type.name()),
        ("sdk_version", SDK_VERSION),
        ("Name", device.name.as_str()),
        ("device_uuid", uuid.as_str()),
    ];
    let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, ip, port, &props[..])?;
    let fullname = info.get_fullname().to_string();
    daemon.register(info)?;
    info!(name = %device.name, instance, %ip, port, "mdns service registered");
    Ok(Announcement { daemon, fullname })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn discovery() -> (Discovery, watch::Receiver<Option<ConnectTokens>>) {
        let (tx, rx) = watch::channel(None);
        let d = Discovery {
            device: Arc::new(Device::for_test("Living Room")),
            tokens: tx,
        };
        (d, rx)
    }

    #[test]
    fn service_names() {
        assert_eq!(sanitize_service_name("Living Room"), "Living-Room");
        assert_eq!(
            sanitize_service_name(" Kef  LSX (office) "),
            "Kef-LSX-office"
        );
        assert_eq!(sanitize_service_name("a_b"), "a_b");
    }

    #[test]
    fn sdk_version_is_accepted_by_the_desktop_app() {
        let parts: Vec<u32> = SDK_VERSION.split('.').map(|p| p.parse().unwrap()).collect();
        assert_eq!(parts.len(), 3);
        assert!(parts >= vec![0, 9, 5]);
    }

    #[tokio::test]
    async fn connect_request_hands_tokens_to_session() {
        let (d, mut rx) = discovery();
        let body = json!({
            "session_id": "0e5b3c1e-4a6f-4c1e-9b1a-3c2d1e0f9a8b",
            "jwt_qconnect": {"jwt": "j", "exp": 1_900_000_000u64, "endpoint": "wss://x/ws"},
            "jwt_api": {"jwt": "a", "exp": 1}
        });
        let resp = d
            .router()
            .oneshot(
                Request::post("/streamcore/connect-to-qconnect")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // The router (and the sender in it) is gone; the value stays.
        let t = rx.borrow_and_update().clone().unwrap();
        assert_eq!(t.endpoint, "wss://x/ws");
        assert_eq!(t.exp, 1_900_000_000);
    }

    #[tokio::test]
    async fn connect_request_without_ws_token_is_rejected() {
        let (d, rx) = discovery();
        let body = json!({"session_id": "0e5b3c1e-4a6f-4c1e-9b1a-3c2d1e0f9a8b"});
        let resp = d
            .router()
            .oneshot(
                Request::post("/streamcore/connect-to-qconnect")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(rx.borrow().is_none());
    }

    #[tokio::test]
    async fn display_info_shape() {
        let (d, _rx) = discovery();
        let resp = d
            .router()
            .oneshot(
                Request::get("/streamcore/get-display-info")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["type"], "SPEAKER");
        assert_eq!(v["friendly_name"], "Living Room");
        assert_eq!(v["max_audio_quality"], "HIRES_L3");
    }
}
