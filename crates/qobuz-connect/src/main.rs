//! qobuz-connect: a virtual Qobuz Connect speaker that plays on a UPnP/DLNA
//! renderer. Rust port of qobuz-proxy (MIT, © 2026 leolobato), built on the
//! Qobuz Connect reverse engineering in StreamCore32.

mod connect;
mod player;
mod qobuz;
mod relay;
mod status;
mod upnp;
mod web;

use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use connect::{Device, DeviceType};

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Speaker name shown in the Qobuz app.
    #[arg(long, env = "QOBUZ_CONNECT_NAME", default_value = "Qobuz Connect")]
    name: String,
    /// Renderer device description URL, e.g. http://192.168.10.211:8080/description.xml
    #[arg(long, env = "QOBUZ_CONNECT_RENDERER")]
    renderer: String,
    /// Highest quality to ask Qobuz for: 5 MP3, 6 CD, 7 hi-res ≤96 kHz, 27 hi-res ≤192 kHz.
    #[arg(long, env = "QOBUZ_CONNECT_MAX_QUALITY", default_value_t = 27, value_parser = parse_quality)]
    max_quality: u32,
    /// App icon.
    #[arg(long, value_enum, default_value_t = DeviceType::Speaker)]
    device_type: DeviceType,
    /// Web page and Qobuz Connect discovery port.
    #[arg(long, env = "QOBUZ_CONNECT_HTTP_PORT", default_value_t = 8689)]
    http_port: u16,
    /// Audio relay port the renderer fetches streams from.
    #[arg(long, env = "QOBUZ_CONNECT_RELAY_PORT", default_value_t = 7120)]
    relay_port: u16,
    /// LAN address to announce and give the renderer. Default: the address
    /// this machine uses to reach the renderer.
    #[arg(long, env = "QOBUZ_CONNECT_ADVERTISE_IP", value_parser = parse_optional_ip)]
    advertise_ip: Option<MaybeIp>,
    /// Where credentials.json and device.json live.
    #[arg(long, env = "QOBUZ_CONNECT_DATA_DIR", default_value = "data")]
    data_dir: PathBuf,
    /// The renderer's volume is fixed: the app shows no volume control.
    #[arg(long)]
    fixed_volume: bool,
}

/// An address setting where empty means "not set": a MikroTik App lists
/// every setting, some empty.
#[derive(Debug, Clone, Copy)]
struct MaybeIp(Option<IpAddr>);

fn parse_optional_ip(s: &str) -> Result<MaybeIp, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(MaybeIp(None));
    }
    s.parse()
        .map(|ip| MaybeIp(Some(ip)))
        .map_err(|e| format!("{e}"))
}

impl Args {
    /// Settings that may arrive empty from the environment, made usable.
    fn settled(mut self) -> Result<Self> {
        self.renderer = self.renderer.trim().to_string();
        anyhow::ensure!(
            !self.renderer.is_empty(),
            "the renderer is missing: set QOBUZ_CONNECT_RENDERER (or --renderer) to its \
             description URL, e.g. http://192.168.1.20:8080/description.xml"
        );
        if self.name.trim().is_empty() {
            self.name = "Qobuz Connect".into();
        }
        Ok(self)
    }

    fn advertise_ip(&self) -> Option<IpAddr> {
        self.advertise_ip.and_then(|m| m.0)
    }
}

fn parse_quality(s: &str) -> Result<u32, String> {
    match s.parse() {
        Ok(q @ (5 | 6 | 7 | 27)) => Ok(q),
        _ => Err("expected 5, 6, 7 or 27".into()),
    }
}

/// The local address on the route to `target`. No packet is sent.
fn local_ip_towards(target: &str) -> Result<IpAddr> {
    let url = url::Url::parse(target)?;
    // `socket_addrs` takes IPv6 hosts without their brackets, and names too.
    let to = url
        .socket_addrs(|| Some(80))?
        .into_iter()
        .next()
        .context("renderer url has no host")?;
    let sock = UdpSocket::bind(SocketAddr::new(unspecified(to.ip()), 0))?;
    sock.connect(to)?;
    Ok(sock.local_addr()?.ip())
}

/// The any-address of `ip`'s family, to listen where `ip` is reachable.
fn unspecified(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    }
}

/// Ctrl-C, or SIGTERM from a service manager or `container stop`.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                return;
            }
            Err(e) => warn!(error = %e, "cannot listen for SIGTERM"),
        }
    }
    tokio::signal::ctrl_c().await.ok();
}

/// A stable device id, created on first start.
fn device_uuid(data_dir: &Path) -> Result<uuid::Uuid> {
    let path = data_dir.join("device.json");
    if let Ok(raw) = std::fs::read(&path) {
        let v: serde_json::Value = serde_json::from_slice(&raw)?;
        if let Some(u) = v.get("uuid").and_then(|u| u.as_str()) {
            return Ok(uuid::Uuid::parse_str(u)?);
        }
    }
    let u = uuid::Uuid::new_v4();
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(
        &path,
        serde_json::json!({ "uuid": u.to_string() }).to_string(),
    )?;
    Ok(u)
}

/// Colours only on a terminal without `NO_COLOR`, so a container runtime that
/// stores the log (RouterOS, `container logs`) gets plain text.
fn colours(is_terminal: bool, no_color: bool) -> bool {
    is_terminal && !no_color
}

/// On unless `LOG_TIMESTAMPS` is `false`, `0`, `no` or `off` (RouterOS adds
/// its own timestamp to each log line).
fn timestamps(setting: Option<&str>) -> bool {
    !matches!(
        setting.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("false" | "0" | "no" | "off")
    )
}

fn init_logging() {
    let builder = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,mdns_sd=warn")),
        )
        .with_ansi(colours(
            std::io::stdout().is_terminal(),
            std::env::var_os("NO_COLOR").is_some(),
        ));
    if timestamps(std::env::var("LOG_TIMESTAMPS").ok().as_deref()) {
        builder.init();
    } else {
        builder.without_time().init();
    }
}

async fn serve(addr: SocketAddr, router: axum::Router, what: &'static str) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("bind {what} on {addr}"))?;
    info!(%addr, what, "listening");
    axum::serve(listener, router).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .ok();
    let args = Args::parse().settled()?;

    let ip = match args.advertise_ip() {
        Some(ip) => ip,
        None => local_ip_towards(&args.renderer)?,
    };
    let device = Arc::new(Device {
        name: args.name.clone(),
        uuid: device_uuid(&args.data_dir)?,
        device_type: args.device_type,
        max_quality: args.max_quality,
        volume_control: !args.fixed_volume,
    });

    let renderer = upnp::Renderer::from_description(&args.renderer)
        .await
        .with_context(|| format!("renderer {}", args.renderer))?;
    info!(renderer = %renderer.friendly_name, av_transport = %renderer.av_transport, "renderer found");

    let qobuz = Arc::new(qobuz::Qobuz::new(&args.data_dir)?);
    qobuz.load_cached().await;

    // SocketAddr puts an IPv6 address in brackets, as a URL needs.
    let relay = relay::Relay::new(format!("http://{}", SocketAddr::new(ip, args.relay_port)))?;
    let (tokens_tx, tokens_rx) = watch::channel(None);
    let (out_tx, out_rx) = mpsc::channel(64);
    let (ev_tx, ev_rx) = mpsc::channel(64);
    let (status_tx, status_rx) = watch::channel(status::Status::new(args.max_quality));

    let site = web::Web::new(qobuz.clone(), device.clone(), renderer.clone(), status_rx)
        .router()
        .merge(
            connect::discovery::Discovery {
                device: device.clone(),
                tokens: tokens_tx,
            }
            .router(),
        );

    let mdns = connect::discovery::announce(&device, ip, args.http_port)?;

    let session = connect::session::Session {
        device: device.clone(),
        tokens: tokens_rx,
        outgoing: out_rx,
        events: ev_tx,
    };
    let player = player::Player::new(
        renderer,
        qobuz.clone(),
        relay.clone(),
        ev_rx,
        out_tx,
        args.max_quality,
        status_tx,
    );

    info!(
        name = %device.name,
        page = %format!("http://{}/", SocketAddr::new(ip, args.http_port)),
        "qobuz-connect ready"
    );
    let any = unspecified(ip);
    // A task that ends is an error, so a service manager restarts us.
    let result = tokio::select! {
        r = serve(SocketAddr::new(any, args.http_port), site, "web") => r,
        r = serve(SocketAddr::new(any, args.relay_port), relay.router(), "relay") => r,
        _ = session.run() => Err(anyhow::anyhow!("session task ended")),
        _ = player.run() => Err(anyhow::anyhow!("player task ended")),
        _ = shutdown_signal() => {
            info!("shutting down");
            Ok(())
        }
    };
    if let Err(e) = &result {
        error!(error = %e, "stopping");
    }
    // Leave the app's speaker list now, not when the record times out.
    mdns.withdraw();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(extra: &[&str]) -> Result<Args> {
        let mut v = vec!["qobuz-connect"];
        v.extend_from_slice(extra);
        Args::try_parse_from(v)?.settled()
    }

    #[test]
    fn empty_settings_count_as_unset() {
        let a = args(&[
            "--renderer",
            " http://r/d.xml ",
            "--name",
            "",
            "--advertise-ip",
            "",
        ])
        .unwrap();
        assert_eq!(a.renderer, "http://r/d.xml");
        assert_eq!(a.name, "Qobuz Connect");
        assert_eq!(a.advertise_ip(), None);
        let a = args(&["--renderer", "http://r/d.xml", "--advertise-ip", "10.0.0.5"]).unwrap();
        assert_eq!(a.advertise_ip(), Some("10.0.0.5".parse().unwrap()));
    }

    #[test]
    fn missing_renderer_says_what_to_set() {
        let e = args(&["--renderer", "  "]).unwrap_err().to_string();
        assert!(e.contains("QOBUZ_CONNECT_RENDERER"), "{e}");
        assert!(args(&["--renderer", "x", "--advertise-ip", "nope"]).is_err());
    }

    #[test]
    fn route_to_an_ipv6_renderer() {
        // Loopback routes without a network; brackets must not reach connect.
        assert_eq!(
            local_ip_towards("http://[::1]:8080/d.xml").unwrap(),
            "::1".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            local_ip_towards("http://127.0.0.1/d.xml").unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn listen_on_the_advertised_family() {
        assert_eq!(
            unspecified("10.0.0.5".parse().unwrap()),
            "0.0.0.0".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            unspecified("fe80::1".parse().unwrap()),
            "::".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn colours_only_on_a_terminal_without_no_color() {
        assert!(colours(true, false));
        assert!(!colours(false, false));
        assert!(!colours(true, true));
    }

    #[test]
    fn timestamps_on_unless_turned_off() {
        assert!(timestamps(None));
        assert!(timestamps(Some("true")));
        assert!(!timestamps(Some("false")));
        assert!(!timestamps(Some(" OFF ")));
        assert!(!timestamps(Some("0")));
    }
}
