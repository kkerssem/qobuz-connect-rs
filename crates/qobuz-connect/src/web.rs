//! Minimal web page: login state and the Qobuz OAuth round trip.
//! The user signs in on qobuz.com; we only ever see the returned code.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use tracing::warn;

use crate::connect::Device;
use crate::qobuz::{Qobuz, build_oauth_url};
use crate::upnp::xml_escape as esc;

#[derive(Clone)]
pub struct Web {
    pub qobuz: Arc<Qobuz>,
    pub device: Arc<Device>,
    pub renderer_name: String,
}

impl Web {
    pub fn router(self) -> Router {
        Router::new()
            .route("/", get(index))
            .route("/auth/login", get(login))
            .route("/auth/callback", get(callback))
            .route("/auth/logout", post(logout))
            .with_state(self)
    }
}

async fn index(State(w): State<Web>, Query(q): Query<IndexQuery>) -> Html<String> {
    let login = match w.qobuz.credentials().await {
        Some(c) => format!(
            "<p>Logged in to Qobuz as <b>{}</b> (user {}).</p>\
             <form method=post action=/auth/logout><button>Log out</button></form>",
            esc(&c.display_name),
            esc(&c.user_id)
        ),
        None => "<p>Not logged in.</p><p><a href=/auth/login>Log in to Qobuz</a></p>".into(),
    };
    let error = q
        .error
        .map(|e| format!("<p style=color:#b00>Login failed: {}</p>", esc(&e)))
        .unwrap_or_default();
    Html(format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content='width=device-width'>\
         <title>{name}</title><body style='font-family:system-ui;max-width:40em;margin:2em auto'>\
         <h1>{name}</h1>{error}{login}\
         <p>Renderer: {renderer}<br>Max quality: format {q}</p>\
         <p>Open the Qobuz app on the same network and pick <b>{name}</b> as the speaker.</p>",
        name = esc(&w.device.name),
        renderer = esc(&w.renderer_name),
        q = w.device.max_quality,
    ))
}

#[derive(Deserialize)]
struct IndexQuery {
    error: Option<String>,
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
