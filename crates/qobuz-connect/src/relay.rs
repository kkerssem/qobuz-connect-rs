//! Plain-HTTP relay for Qobuz streams.
//!
//! Renderers like the KEF LSX cannot play HTTPS, so they get
//! `http://<us>:7120/audio/<track>.flac` and we stream the Qobuz CDN URL
//! through, forwarding `Range` for seeks. Port of
//! `backends/dlna/proxy_server.py` without the mid-stream resume and URL
//! refresh (see docs/design.md).

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

/// How many registered tracks to keep (current, next, a couple of old ones
/// a renderer may still re-request).
const KEEP: usize = 8;

#[derive(Debug, Clone)]
struct Entry {
    key: String,
    url: String,
    mime: String,
}

#[derive(Clone)]
pub struct Relay {
    base_url: String,
    /// Differs per run, so a URL is never reused across restarts.
    run: u64,
    seq: Arc<AtomicU64>,
    entries: Arc<RwLock<VecDeque<Entry>>>,
    http: reqwest::Client,
}

/// A track's relay key: unique per registration and per run. Renderers keep
/// state per URL: the KEF LSX resumes a URL it has seen at its old position,
/// and some ignore SetAVTransportURI with the URL they already have.
fn relay_key(track_id: u32, run: u64, seq: u64) -> String {
    format!("{track_id}-{run:x}-{seq}")
}

pub fn extension(mime: &str) -> &'static str {
    match mime {
        "audio/mpeg" | "audio/mp3" => "mp3",
        _ => "flac",
    }
}

impl Relay {
    /// `base_url` is what renderers use to reach us, e.g. `http://192.168.10.5:7120`.
    pub fn new(base_url: String) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let run = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Ok(Self {
            base_url,
            run,
            seq: Arc::default(),
            entries: Arc::default(),
            http,
        })
    }

    /// Registers a Qobuz URL and returns the plain-HTTP URL for the renderer.
    pub async fn register(&self, track_id: u32, url: &str, mime: &str) -> String {
        let key = relay_key(track_id, self.run, self.seq.fetch_add(1, Ordering::Relaxed));
        let mut e = self.entries.write().await;
        e.push_back(Entry {
            key: key.clone(),
            url: url.to_string(),
            mime: mime.to_string(),
        });
        while e.len() > KEEP {
            e.pop_front();
        }
        format!("{}/audio/{key}.{}", self.base_url, extension(mime))
    }

    async fn lookup(&self, key: &str) -> Option<Entry> {
        self.entries
            .read()
            .await
            .iter()
            .rev()
            .find(|e| e.key == key)
            .cloned()
    }

    pub fn router(self) -> Router {
        Router::new()
            .route("/audio/{file}", get(audio))
            .with_state(self)
    }
}

/// Logs how much of a stream went out when the renderer closes it.
struct StreamLog {
    key: String,
    started: Instant,
    sent: Arc<AtomicU64>,
}

impl Drop for StreamLog {
    fn drop(&mut self) {
        info!(
            key = %self.key,
            bytes = self.sent.load(Ordering::Relaxed),
            secs = self.started.elapsed().as_secs_f32(),
            "relay stream closed"
        );
    }
}

async fn audio(
    State(relay): State<Relay>,
    method: Method,
    Path(file): Path<String>,
    headers: HeaderMap,
) -> Response {
    let key = file.rsplit_once('.').map_or(file.as_str(), |(k, _)| k);
    let Some(entry) = relay.lookup(key).await else {
        return (StatusCode::NOT_FOUND, "unknown track").into_response();
    };
    let range = headers.get(header::RANGE).cloned();
    debug!(key, %method, range = ?range, "relay request");

    let mut req = if method == Method::HEAD {
        relay.http.head(&entry.url)
    } else {
        relay.http.get(&entry.url)
    };
    if let Some(r) = &range {
        req = req.header(header::RANGE, r);
    }
    let started = Instant::now();
    let upstream = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            warn!(key, error = %e, "relay upstream request failed");
            return (StatusCode::BAD_GATEWAY, "upstream failed").into_response();
        }
    };
    let status = upstream.status();
    if !status.is_success() {
        warn!(key, %status, range = ?range, "relay upstream refused");
        return refused(status, upstream.headers());
    }
    info!(
        key,
        %status,
        range = ?range,
        ttfb_ms = started.elapsed().as_millis() as u64,
        "relay upstream answered"
    );

    let mut b = Response::builder()
        .status(status.as_u16())
        .header(header::CONTENT_TYPE, &entry.mime)
        .header(header::ACCEPT_RANGES, "bytes");
    for h in [header::CONTENT_LENGTH, header::CONTENT_RANGE] {
        if let Some(v) = upstream.headers().get(&h) {
            b = b.header(h, v);
        }
    }
    if method == Method::HEAD {
        return b.body(Body::empty()).unwrap_or_default();
    }

    let sent = Arc::new(AtomicU64::new(0));
    let log = StreamLog {
        key: key.to_string(),
        started,
        sent: sent.clone(),
    };
    let stream = upstream.bytes_stream().map(move |chunk| {
        let _keep = &log;
        if let Ok(c) = &chunk {
            sent.fetch_add(c.len() as u64, Ordering::Relaxed);
        }
        chunk
    });
    b.body(Body::from_stream(stream)).unwrap_or_default()
}

/// What the renderer gets when the CDN says no. A client error (416 for a
/// range past the end, 403/404 for an expired link) goes through as is, so
/// the renderer sees what really happened; a server error is a 502.
fn refused(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) -> Response {
    if !status.is_client_error() {
        return (StatusCode::BAD_GATEWAY, format!("upstream {status}")).into_response();
    }
    let mut b = Response::builder().status(status.as_u16());
    if let Some(v) = headers.get(header::CONTENT_RANGE) {
        b = b.header(header::CONTENT_RANGE, v);
    }
    b.body(Body::empty()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_errors_pass_through_server_errors_become_502() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(header::CONTENT_RANGE, "bytes */1000".parse().unwrap());
        let r = refused(reqwest::StatusCode::RANGE_NOT_SATISFIABLE, &h);
        assert_eq!(r.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(r.headers()[header::CONTENT_RANGE], "bytes */1000");
        let r = refused(reqwest::StatusCode::FORBIDDEN, &Default::default());
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = refused(
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            &Default::default(),
        );
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn register_builds_url_and_evicts_old_entries() {
        let r = Relay::new("http://10.0.0.5:7120".into()).unwrap();
        let first = r.register(1, "https://cdn/1", "audio/flac").await;
        assert!(first.starts_with("http://10.0.0.5:7120/audio/1-"));
        assert!(first.ends_with(".flac"));
        let key = first.rsplit('/').next().unwrap().trim_end_matches(".flac");
        assert_eq!(r.lookup(key).await.unwrap().url, "https://cdn/1");
        for i in 0..KEEP as u32 {
            r.register(100 + i, "u", "audio/mpeg").await;
        }
        assert!(r.lookup(key).await.is_none());
    }

    #[test]
    fn keys_differ_per_registration_and_per_run() {
        assert_ne!(relay_key(7, 1, 0), relay_key(7, 1, 1));
        // A restart counts from 0 again: the run keeps the URL new.
        assert_ne!(relay_key(7, 1, 0), relay_key(7, 2, 0));
    }

    #[test]
    fn extension_by_mime() {
        assert_eq!(extension("audio/mpeg"), "mp3");
        assert_eq!(extension("audio/flac"), "flac");
    }
}
