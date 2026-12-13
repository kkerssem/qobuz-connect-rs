//! The speaker's web page: what is playing, the link to the app, the
//! renderer, and the Qobuz OAuth round trip. The user signs in on qobuz.com;
//! we only ever see the returned code.
//!
//! The page is static (`web.html`) and fills itself from `/api/status`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{Html, IntoResponse, Json, Redirect, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tracing::warn;

use crate::connect::Device;
use crate::connect::codec::now_ms;
use crate::qobuz::{Qobuz, build_oauth_url};
use crate::status::Status;
use crate::upnp::{Renderer, TransportState, xml_escape as esc};

const PAGE: &str = include_str!("web.html");
/// Renderer answers are reused for this long, so open pages do not add a
/// SOAP round per request.
const RENDERER_CACHE: Duration = Duration::from_secs(2);
/// A renderer that does not answer within this counts as unreachable.
const RENDERER_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct Web {
    qobuz: Arc<Qobuz>,
    device: Arc<Device>,
    renderer: Renderer,
    status: watch::Receiver<Status>,
    live: Arc<Mutex<Option<(Instant, RendererLive)>>>,
}

/// What the renderer says right now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RendererLive {
    pub reachable: bool,
    /// playing, paused, stopped, transitioning, no_media or other.
    pub transport: Option<&'static str>,
    pub volume: Option<u32>,
    pub muted: Option<bool>,
}

#[derive(Serialize)]
struct ApiStatus {
    now_ms: u64,
    speaker: Speaker,
    account: Account,
    player: Status,
    renderer: RendererInfo,
}

#[derive(Serialize)]
struct Speaker {
    name: String,
}

#[derive(Serialize)]
struct Account {
    logged_in: bool,
    name: Option<String>,
    user_id: Option<String>,
}

#[derive(Serialize)]
struct RendererInfo {
    name: String,
    model: String,
    address: String,
    #[serde(flatten)]
    live: RendererLive,
}

fn transport_name(t: TransportState) -> &'static str {
    match t {
        TransportState::Playing => "playing",
        TransportState::Paused => "paused",
        TransportState::Stopped => "stopped",
        TransportState::Transitioning => "transitioning",
        TransportState::NoMedia => "no_media",
        TransportState::Other => "other",
    }
}

impl Web {
    pub fn new(
        qobuz: Arc<Qobuz>,
        device: Arc<Device>,
        renderer: Renderer,
        status: watch::Receiver<Status>,
    ) -> Self {
        Self {
            qobuz,
            device,
            renderer,
            status,
            live: Arc::new(Mutex::new(None)),
        }
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/", get(index))
            .route("/api/status", get(api_status))
            .route("/auth/login", get(login))
            .route("/auth/callback", get(callback))
            .route("/auth/logout", post(logout))
            .with_state(self)
    }

    /// Read-only questions to the renderer, cached briefly. Concurrent
    /// requests wait for one round instead of each asking.
    async fn renderer_live(&self) -> RendererLive {
        let mut cache = self.live.lock().await;
        if let Some((at, live)) = cache.as_ref()
            && at.elapsed() < RENDERER_CACHE
        {
            return live.clone();
        }
        let r = &self.renderer;
        let ask = async { tokio::join!(r.transport_state(), r.volume(), r.muted()) };
        let live = match tokio::time::timeout(RENDERER_TIMEOUT, ask).await {
            Ok((ts, vol, mute)) => RendererLive {
                reachable: ts.is_ok(),
                transport: ts.ok().map(transport_name),
                volume: vol.ok().flatten(),
                muted: mute.ok().flatten(),
            },
            Err(_) => RendererLive::default(),
        };
        *cache = Some((Instant::now(), live.clone()));
        live
    }
}

async fn index(State(w): State<Web>) -> Html<String> {
    Html(PAGE.replace("{{NAME}}", &esc(&w.device.name)))
}

async fn api_status(State(w): State<Web>) -> Json<ApiStatus> {
    let creds = w.qobuz.credentials().await;
    let player = w.status.borrow().clone();
    let live = w.renderer_live().await;
    Json(ApiStatus {
        now_ms: now_ms(),
        speaker: Speaker {
            name: w.device.name.clone(),
        },
        account: Account {
            logged_in: creds.is_some(),
            name: creds
                .as_ref()
                .map(|c| c.display_name.clone())
                .filter(|n| !n.is_empty()),
            user_id: creds.map(|c| c.user_id),
        },
        player,
        renderer: RendererInfo {
            name: w.renderer.friendly_name.clone(),
            model: w.renderer.model.clone(),
            address: w.renderer.address(),
            live,
        },
    })
}

/// Redirects to the Qobuz sign-in page; it comes back to `/auth/callback` on
/// the host the browser used to reach us.
async fn login(headers: HeaderMap) -> Response {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return Redirect::to("/?error=no+host").into_response();
    };
    Redirect::to(&build_oauth_url(&format!("http://{host}/auth/callback"))).into_response()
}

#[derive(Deserialize)]
struct Callback {
    code_autorisation: Option<String>,
}

async fn callback(State(w): State<Web>, Query(q): Query<Callback>) -> Redirect {
    let Some(code) = q.code_autorisation else {
        return Redirect::to("/?error=missing+code");
    };
    match w.qobuz.complete_oauth(&code).await {
        Ok(_) => Redirect::to("/"),
        Err(e) => {
            warn!(error = %e, "qobuz oauth exchange failed");
            Redirect::to("/?error=exchange+failed")
        }
    }
}

async fn logout(State(w): State<Web>) -> Redirect {
    w.qobuz.logout().await;
    Redirect::to("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use tower::ServiceExt;

    fn web(name: &str) -> (Web, watch::Sender<Status>) {
        let dir = std::env::temp_dir().join(format!("qc-web-test-{}", std::process::id()));
        let (tx, rx) = watch::channel(Status::new(27));
        let w = Web::new(
            Arc::new(Qobuz::new(&dir).unwrap()),
            Arc::new(Device::for_test(name)),
            // Nothing listens on port 9: the renderer is unreachable.
            Renderer::for_test("http://127.0.0.1:9/"),
            rx,
        );
        (w, tx)
    }

    async fn get(w: Web, uri: &str) -> (u16, String) {
        let resp = w
            .router()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body = to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn page_escapes_the_speaker_name() {
        let (w, _tx) = web("Kitchen <b>&</b>");
        let (status, body) = get(w, "/").await;
        assert_eq!(status, 200);
        assert!(body.contains("Kitchen &lt;b&gt;&amp;&lt;/b&gt;"));
        assert!(!body.contains("<b>&</b>"));
        assert!(!body.contains("{{NAME}}"));
    }

    #[tokio::test]
    async fn status_reports_player_and_unreachable_renderer() {
        let (w, tx) = web("Office");
        tx.send_modify(|s| {
            s.state = "playing";
            s.quality = Some("CD FLAC 16-bit / 44.1 kHz".into());
        });
        let (status, body) = get(w, "/api/status").await;
        assert_eq!(status, 200);
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["speaker"]["name"], "Office");
        assert_eq!(v["account"]["logged_in"], false);
        assert_eq!(v["player"]["link"], "waiting");
        assert_eq!(v["player"]["state"], "playing");
        assert_eq!(v["player"]["quality"], "CD FLAC 16-bit / 44.1 kHz");
        assert_eq!(v["player"]["max_quality"], "Hi-Res, up to 24-bit / 192 kHz");
        assert_eq!(v["renderer"]["name"], "Test Renderer");
        assert_eq!(v["renderer"]["address"], "127.0.0.1:9");
        assert_eq!(v["renderer"]["reachable"], false);
        assert!(v["renderer"]["volume"].is_null());
    }
}
