//! Qobuz REST API: OAuth login, streaming session, file URLs, track metadata.
//!
//! Port of `auth/oauth.py` and `auth/api_client.py` in qobuz-proxy. This is
//! not an official API client: it uses the Qobuz desktop app's OAuth app id
//! and secret, as qobuz-proxy does. They are kept here, in one place.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

pub const API_BASE: &str = "https://www.qobuz.com/api.json/0.2";
pub const OAUTH_URL: &str = "https://www.qobuz.com/signin/oauth";
/// Qobuz desktop app credentials (same as qobuz-proxy).
pub const APP_ID: &str = "304027809";
const APP_SECRET: &str = "96c4538ca81015a5be0c1d5bd9573844";
const OAUTH_PRIVATE_KEY: &str = "6lz8C03UDIC7";

/// The logged-in user. Persisted in `credentials.json` in the data dir.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub user_id: String,
    pub user_auth_token: String,
    #[serde(default)]
    pub display_name: String,
}

/// A stream URL from `track/getFileUrl`.
#[derive(Debug, Clone)]
pub struct FileUrl {
    pub url: String,
    pub format_id: u32,
    pub mime_type: String,
    pub sampling_rate_hz: u32,
    pub bit_depth: u32,
}

/// Qobuz answered but has no stream for the track (not in this region, not
/// streamable, removed). Skipping it makes sense; a network or login failure
/// would fail every track the same way, so it is not this.
#[derive(Debug)]
pub struct Unavailable(pub String);

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not available: {}", self.0)
    }
}

impl std::error::Error for Unavailable {}

/// A `session/start` without `expires_at` is reused for this long. A session
/// Qobuz drops earlier is caught by the 401/403 retry in `file_url`.
const SESSION_DEFAULT_S: u64 = 600;

/// Track metadata from `track/get`.
#[derive(Debug, Clone, Default)]
pub struct TrackMeta {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub duration_ms: u32,
}

pub struct Qobuz {
    http: reqwest::Client,
    creds_path: PathBuf,
    creds: RwLock<Option<Credentials>>,
    /// `X-Session-Id` and its expiry (epoch seconds).
    session: Mutex<Option<(String, u64)>>,
}

pub fn build_oauth_url(redirect_url: &str) -> String {
    let mut u = url::Url::parse(OAUTH_URL).expect("static url");
    u.query_pairs_mut()
        .append_pair("ext_app_id", APP_ID)
        .append_pair("redirect_url", redirect_url);
    u.into()
}

/// MD5 request signature: `object + method + sorted(key + value) + ts + secret`.
pub fn request_sig(obj_method: &str, params: &[(&str, &str)], ts: &str) -> String {
    let mut sorted: Vec<_> = params.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut s = String::from(obj_method);
    for (k, v) in sorted {
        s.push_str(k);
        s.push_str(v);
    }
    s.push_str(ts);
    s.push_str(APP_SECRET);
    md5_hex(&s)
}

fn md5_hex(s: &str) -> String {
    Md5::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn request_ts() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:06}", d.as_secs(), d.subsec_micros())
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sampling rate in Hz; Qobuz answers in kHz (`44.1`, `96`).
fn hz(v: Option<&Value>) -> u32 {
    match v.and_then(Value::as_f64) {
        Some(k) if k < 1000.0 => (k * 1000.0).round() as u32,
        Some(h) => h as u32,
        None => 0,
    }
}

pub fn parse_file_url(v: &Value, requested: u32) -> Option<FileUrl> {
    Some(FileUrl {
        url: v.get("url")?.as_str()?.to_string(),
        format_id: v
            .get("format_id")
            .and_then(Value::as_u64)
            .map(|f| f as u32)
            .unwrap_or(requested),
        mime_type: v
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("audio/flac")
            .to_string(),
        sampling_rate_hz: hz(v.get("sampling_rate")),
        bit_depth: v.get("bit_depth").and_then(Value::as_u64).unwrap_or(0) as u32,
    })
}

pub fn parse_track(v: &Value) -> TrackMeta {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
    let album = v.get("album");
    let image = album.and_then(|a| a.get("image"));
    TrackMeta {
        title: s(v.get("title")),
        artist: s(v.get("performer").and_then(|p| p.get("name"))).if_empty(|| {
            s(album
                .and_then(|a| a.get("artist"))
                .and_then(|a| a.get("name")))
        }),
        album: s(album.and_then(|a| a.get("title"))),
        art_url: s(image.and_then(|i| i.get("large")))
            .if_empty(|| s(image.and_then(|i| i.get("small")))),
        duration_ms: v.get("duration").and_then(Value::as_u64).unwrap_or(0) as u32 * 1000,
    }
}

/// Writes a file only its owner can read: it holds the Qobuz user token.
async fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let (path, data) = (path.to_path_buf(), data.to_vec());
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut f = opts.open(&path)?;
        // `mode` only applies to a new file; an older one may be world-readable.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(&data)
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Makes an existing file owner-only. No-op off Unix.
async fn restrict(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// A `file_url_once` failure: worth one more try with a new session, or not.
enum Retry {
    Session,
    No(anyhow::Error),
}

impl From<anyhow::Error> for Retry {
    fn from(e: anyhow::Error) -> Self {
        Retry::No(e)
    }
}

trait IfEmpty {
    fn if_empty(self, f: impl FnOnce() -> String) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, f: impl FnOnce() -> String) -> String {
        if self.is_empty() { f() } else { self }
    }
}

impl Qobuz {
    pub fn new(data_dir: &Path) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("Mozilla/5.0")
            .build()?;
        Ok(Self {
            http,
            creds_path: data_dir.join("credentials.json"),
            creds: RwLock::new(None),
            session: Mutex::new(None),
        })
    }

    pub async fn credentials(&self) -> Option<Credentials> {
        self.creds.read().await.clone()
    }

    /// Loads cached credentials and checks them with `user/login`. A network
    /// failure keeps them (validity unknown); a 401/403 drops them.
    pub async fn load_cached(&self) {
        let Ok(raw) = tokio::fs::read(&self.creds_path).await else {
            return;
        };
        let Ok(c) = serde_json::from_slice::<Credentials>(&raw) else {
            warn!(path = %self.creds_path.display(), "unreadable credentials file");
            return;
        };
        // Files saved by older versions were readable by everyone.
        if let Err(e) = restrict(&self.creds_path).await {
            warn!(error = %e, path = %self.creds_path.display(), "cannot make credentials file private");
        }
        match self.user_login(&c.user_auth_token).await {
            Ok(Some(_)) | Err(_) => {
                info!(user_id = %c.user_id, "qobuz credentials loaded");
                *self.creds.write().await = Some(c);
            }
            Ok(None) => warn!("cached qobuz token rejected, log in again"),
        }
    }

    /// `user/login` with a token. `Ok(None)` = token rejected.
    async fn user_login(&self, token: &str) -> Result<Option<Value>> {
        let resp = self
            .http
            .post(format!("{API_BASE}/user/login"))
            .header("X-App-Id", APP_ID)
            .header("X-User-Auth-Token", token)
            .header("Content-Type", "text/plain;charset=UTF-8")
            .body("extra=partner")
            .send()
            .await?;
        match resp.status().as_u16() {
            200 => Ok(Some(resp.json().await?)),
            401 | 403 => Ok(None),
            s => bail!("user/login: HTTP {s}"),
        }
    }

    /// Exchanges an OAuth `code_autorisation` for a user token and saves it.
    pub async fn complete_oauth(&self, code: &str) -> Result<Credentials> {
        let resp = self
            .http
            .get(format!("{API_BASE}/oauth/callback"))
            .query(&[("code", code), ("private_key", OAUTH_PRIVATE_KEY)])
            .header("X-App-Id", APP_ID)
            .send()
            .await?;
        if !resp.status().is_success() {
            bail!("oauth/callback: HTTP {}", resp.status());
        }
        let v: Value = resp.json().await?;
        let token = v
            .get("token")
            .and_then(Value::as_str)
            .context("oauth/callback: no token")?
            .to_string();
        let user_id = match v.get("user_id") {
            Some(Value::String(s)) => s.clone(),
            Some(n) => n.to_string(),
            None => bail!("oauth/callback: no user_id"),
        };
        let profile = self
            .user_login(&token)
            .await?
            .context("token rejected by user/login")?;
        let display_name = profile
            .pointer("/user/display_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let c = Credentials {
            user_id,
            user_auth_token: token,
            display_name,
        };
        if let Some(dir) = self.creds_path.parent() {
            tokio::fs::create_dir_all(dir).await.ok();
        }
        write_private(&self.creds_path, &serde_json::to_vec_pretty(&c)?).await?;
        info!(user_id = %c.user_id, "qobuz login saved");
        *self.creds.write().await = Some(c.clone());
        *self.session.lock().await = None;
        Ok(c)
    }

    pub async fn logout(&self) {
        *self.creds.write().await = None;
        *self.session.lock().await = None;
        tokio::fs::remove_file(&self.creds_path).await.ok();
        info!("qobuz logged out");
    }

    async fn token(&self) -> Result<String> {
        Ok(self
            .creds
            .read()
            .await
            .as_ref()
            .context("not logged in to qobuz")?
            .user_auth_token
            .clone())
    }

    /// `session/start` → `X-Session-Id`, cached until a minute before expiry.
    async fn session_id(&self) -> Result<String> {
        let mut s = self.session.lock().await;
        if let Some((id, exp)) = s.as_ref()
            && *exp > now_s() + 60
        {
            return Ok(id.clone());
        }
        let ts = request_ts();
        let sig = request_sig("sessionstart", &[("profile", "qbz-1")], &ts);
        let resp = self
            .http
            .post(format!("{API_BASE}/session/start"))
            .header("X-App-Id", APP_ID)
            .header("X-User-Auth-Token", self.token().await?)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("profile=qbz-1&request_ts={ts}&request_sig={sig}"))
            .send()
            .await?;
        if !resp.status().is_success() {
            bail!("session/start: HTTP {}", resp.status());
        }
        let v: Value = resp.json().await?;
        let id = v
            .get("session_id")
            .and_then(Value::as_str)
            .context("session/start: no session_id")?
            .to_string();
        let exp = v
            .get("expires_at")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| now_s() + SESSION_DEFAULT_S);
        debug!(expires_at = exp, "qobuz streaming session started");
        *s = Some((id.clone(), exp));
        Ok(id)
    }

    /// `track/getFileUrl` at up to `format_id` (5, 6, 7, 27). Qobuz returns
    /// the best version the track has up to that.
    pub async fn file_url(&self, track_id: u32, format_id: u32) -> Result<FileUrl> {
        match self.file_url_once(track_id, format_id).await {
            Err(Retry::Session) => {
                // The cached streaming session may have expired early.
                debug!(
                    track_id,
                    "getFileUrl refused, starting a new streaming session"
                );
                *self.session.lock().await = None;
                match self.file_url_once(track_id, format_id).await {
                    Err(Retry::Session) => bail!("track/getFileUrl {track_id}: refused"),
                    Err(Retry::No(e)) => Err(e),
                    Ok(f) => Ok(f),
                }
            }
            Err(Retry::No(e)) => Err(e),
            Ok(f) => Ok(f),
        }
    }

    async fn file_url_once(&self, track_id: u32, format_id: u32) -> Result<FileUrl, Retry> {
        let session = match self.session_id().await {
            Ok(s) => Some(s),
            Err(e) => {
                warn!(error = %e, "no streaming session, trying without");
                None
            }
        };
        let ts = request_ts();
        let (tid, fid) = (track_id.to_string(), format_id.to_string());
        let sig = request_sig(
            "trackgetFileUrl",
            &[
                ("format_id", &fid),
                ("intent", "stream"),
                ("track_id", &tid),
            ],
            &ts,
        );
        let used_session = session.is_some();
        let mut req = self
            .http
            .get(format!("{API_BASE}/track/getFileUrl"))
            .query(&[
                ("format_id", fid.as_str()),
                ("intent", "stream"),
                ("track_id", tid.as_str()),
                ("request_ts", ts.as_str()),
                ("request_sig", sig.as_str()),
            ])
            .header("X-App-Id", APP_ID)
            .header("X-User-Auth-Token", self.token().await?);
        if let Some(s) = session {
            req = req.header("X-Session-Id", s);
        }
        let resp = req.send().await.map_err(anyhow::Error::from)?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        match status.as_u16() {
            200..=299 => parse_file_url(&v, format_id).ok_or_else(|| {
                Retry::No(Unavailable(format!("track {track_id} has no url: {v}")).into())
            }),
            401 | 403 if used_session => Err(Retry::Session),
            // Not 400: a bad signature fails every track the same way.
            404 => Err(Retry::No(
                Unavailable(format!("track/getFileUrl {track_id}: HTTP {status}: {v}")).into(),
            )),
            _ => Err(Retry::No(anyhow::anyhow!(
                "track/getFileUrl {track_id}: HTTP {status}: {v}"
            ))),
        }
    }

    /// `track/get` metadata.
    pub async fn track(&self, track_id: u32) -> Result<TrackMeta> {
        let ts = request_ts();
        let tid = track_id.to_string();
        let sig = request_sig("trackget", &[("app_id", APP_ID), ("track_id", &tid)], &ts);
        let resp = self
            .http
            .get(format!("{API_BASE}/track/get"))
            .query(&[
                ("track_id", tid.as_str()),
                ("app_id", APP_ID),
                ("request_ts", ts.as_str()),
                ("request_sig", sig.as_str()),
            ])
            .header("X-App-Id", APP_ID)
            .header("X-User-Auth-Token", self.token().await?)
            .send()
            .await?;
        if !resp.status().is_success() {
            bail!("track/get {track_id}: HTTP {}", resp.status());
        }
        Ok(parse_track(&resp.json().await?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    #[tokio::test]
    async fn credentials_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("qc-creds-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("credentials.json");
        // An older, world-readable file is tightened on rewrite.
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"{}").await.unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn md5_hex_known_value() {
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn signature_sorts_params_and_matches_python() {
        // Python: md5("trackgetFileUrl" "format_id27" "intentstream" "track_id123"
        //             "1700000000.000000" APP_SECRET)
        let s = request_sig(
            "trackgetFileUrl",
            &[
                ("track_id", "123"),
                ("intent", "stream"),
                ("format_id", "27"),
            ],
            "1700000000.000000",
        );
        let expected = md5_hex(&format!(
            "trackgetFileUrlformat_id27intentstreamtrack_id1231700000000.000000{APP_SECRET}"
        ));
        assert_eq!(s, expected);
        assert_eq!(s.len(), 32);
    }

    #[test]
    fn oauth_url_encodes_redirect() {
        let u = build_oauth_url("http://192.168.1.5:8689/auth/callback");
        assert!(u.starts_with("https://www.qobuz.com/signin/oauth?ext_app_id=304027809"));
        assert!(u.contains("redirect_url=http%3A%2F%2F192.168.1.5%3A8689%2Fauth%2Fcallback"));
    }

    #[test]
    fn file_url_sampling_rate_in_khz() {
        let v = json!({"url": "https://x/a.flac", "format_id": 7, "mime_type": "audio/flac",
                       "sampling_rate": 96, "bit_depth": 24});
        let f = parse_file_url(&v, 27).unwrap();
        assert_eq!(
            (f.format_id, f.sampling_rate_hz, f.bit_depth),
            (7, 96_000, 24)
        );
        let v = json!({"url": "u", "sampling_rate": 44.1});
        let f = parse_file_url(&v, 6).unwrap();
        assert_eq!((f.format_id, f.sampling_rate_hz), (6, 44_100));
        assert!(parse_file_url(&json!({"restrictions": []}), 6).is_none());
    }

    #[test]
    fn track_metadata_fields() {
        let v = json!({"title": "So What", "duration": 562,
            "performer": {"name": "Miles Davis"},
            "album": {"title": "Kind of Blue", "image": {"small": "s.jpg", "large": "l.jpg"}}});
        let t = parse_track(&v);
        assert_eq!(t.title, "So What");
        assert_eq!(t.artist, "Miles Davis");
        assert_eq!(t.album, "Kind of Blue");
        assert_eq!(t.art_url, "l.jpg");
        assert_eq!(t.duration_ms, 562_000);
    }

    #[test]
    fn track_artist_falls_back_to_album_artist() {
        let v = json!({"title": "t", "album": {"artist": {"name": "A"}}});
        assert_eq!(parse_track(&v).artist, "A");
    }
}
