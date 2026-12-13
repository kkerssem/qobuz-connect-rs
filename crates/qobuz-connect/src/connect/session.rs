//! The websocket to the Qobuz Connect cloud. Port of `connect/ws_manager.py`.
//!
//! One task owns the socket. Outgoing messages come in over a channel and are
//! encoded right before they are sent, so envelope ids reach the server in
//! order. Messages produced while disconnected are dropped: everything we send
//! is current state that gets re-sent after reconnecting.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use qconnect_proto as pb;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tracing::{debug, info, warn};

use super::codec::{self, Encoder, Inbound, JoinInfo, JoinReason, msg};
use super::{ConnectTokens, Device, SessionEvent};

const PING_INTERVAL: Duration = Duration::from_secs(10);
const RX_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Do not connect with a token that expires within this many seconds.
const TOKEN_MARGIN_S: u64 = 60;

fn now_s() -> u64 {
    codec::now_ms() / 1000
}

/// Why a connection ended.
enum End {
    /// The app selected us again (new or same tokens): reconnect now.
    Reselected,
    /// Dropped or closed: reconnect with backoff.
    Lost,
}

/// Translates one inbound message into a player event.
pub fn to_event(m: pb::QConnectMessage) -> Option<SessionEvent> {
    match m.message_type? {
        msg::SRVR_RNDR_SET_ACTIVE => {
            // A present payload with the bool left out means false.
            let a = m.srvr_rndr_set_active?;
            Some(SessionEvent::Active(a.active.unwrap_or(false)))
        }
        msg::SRVR_RNDR_SET_STATE => m.srvr_rndr_set_state.map(SessionEvent::SetState),
        msg::SRVR_RNDR_SET_VOLUME => {
            let v = m.srvr_rndr_set_volume?;
            Some(SessionEvent::SetVolume {
                volume: v.volume,
                delta: v.volume_delta,
            })
        }
        msg::SRVR_RNDR_SET_MAX_AUDIO_QUALITY => {
            let q = m.srvr_rndr_set_max_audio_quality?.max_audio_quality?;
            Some(SessionEvent::SetMaxQuality(codec::protocol_to_quality(q)))
        }
        other => {
            debug!(message_type = other, "unhandled qconnect message");
            None
        }
    }
}

pub struct Session {
    pub device: Arc<Device>,
    pub tokens: watch::Receiver<Option<ConnectTokens>>,
    pub outgoing: mpsc::Receiver<pb::QConnectMessage>,
    pub events: mpsc::Sender<SessionEvent>,
}

impl Session {
    pub async fn run(mut self) {
        let mut enc = Encoder::new(*self.device.uuid.as_bytes());
        let mut active = false;
        // Tokens only ever arrive from an app selection, so the first join
        // asks for activation; so does every later selection.
        let mut activate = true;
        let mut backoff = Duration::from_secs(1);
        loop {
            // Wait for tokens from the app.
            if self.tokens.wait_for(Option::is_some).await.is_err() {
                return;
            }
            let Some(tokens) = self.tokens.borrow_and_update().clone() else {
                continue;
            };
            if tokens.exp < now_s() + TOKEN_MARGIN_S {
                warn!("qconnect token expired, waiting for the app to select this speaker again");
                if self.tokens.changed().await.is_err() {
                    return;
                }
                activate = true;
                continue;
            }
            while self.outgoing.try_recv().is_ok() {}

            let session_uuid = match uuid::Uuid::parse_str(&tokens.session_id) {
                Ok(u) => *u.as_bytes(),
                Err(_) => {
                    warn!("invalid session id from app");
                    if self.tokens.changed().await.is_err() {
                        return;
                    }
                    continue;
                }
            };
            let reason = if activate {
                JoinReason::ControllerRequest
            } else {
                JoinReason::Reconnection
            };
            let join = codec::join_session(&JoinInfo {
                device_uuid: *self.device.uuid.as_bytes(),
                session_uuid,
                friendly_name: &self.device.name,
                device_type: self.device.device_type.wire(),
                max_quality: self.device.max_quality,
                volume_control: self.device.volume_control,
                is_active: activate || active,
                reason,
            });
            activate = false;

            let end = match self
                .connection(&tokens, &mut enc, session_uuid, join, &mut active)
                .await
            {
                Ok(end) => {
                    backoff = Duration::from_secs(1);
                    end
                }
                Err(e) => {
                    warn!(error = %e, "qconnect connection failed");
                    End::Lost
                }
            };
            self.events.send(SessionEvent::Disconnected).await.ok();
            match end {
                End::Reselected => activate = true,
                End::Lost => {
                    info!(secs = backoff.as_secs(), "qconnect reconnecting");
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        r = self.tokens.changed() => {
                            if r.is_err() { return; }
                            activate = true;
                        }
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    async fn connection(
        &mut self,
        tokens: &ConnectTokens,
        enc: &mut Encoder,
        session_uuid: [u8; 16],
        join: pb::QConnectMessage,
        active: &mut bool,
    ) -> Result<End> {
        let mut req = tokens
            .endpoint
            .as_str()
            .into_client_request()
            .context("bad websocket endpoint")?;
        let h = req.headers_mut();
        h.insert("Origin", HeaderValue::from_static("https://play.qobuz.com"));
        // No `Sec-WebSocket-Protocol: qws`: qobuz-proxy sends it, but the
        // server never echoes it back, and tungstenite then fails the
        // handshake ("Server sent no subprotocol"). The server ignores it.
        info!(endpoint = %tokens.endpoint.get(..40).unwrap_or(&tokens.endpoint), "qconnect connecting");
        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio_tungstenite::connect_async(req),
        )
        .await
        .context("connect timeout")??;

        let is_active = join
            .rndr_srvr_join_session
            .as_ref()
            .and_then(|j| j.is_active)
            .unwrap_or(false);
        ws.send(Message::Binary(enc.authenticate(&tokens.jwt).into()))
            .await?;
        ws.send(Message::Binary(enc.subscribe(&session_uuid).into()))
            .await?;
        ws.send(Message::Binary(enc.batch(vec![join]).into()))
            .await?;
        info!(device = %self.device.name, is_active, "qconnect joined session");
        self.events.send(SessionEvent::Connected).await.ok();

        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.reset();
        let mut last_rx = Instant::now();
        loop {
            tokio::select! {
                frame = ws.next() => {
                    let Some(frame) = frame else { return Ok(End::Lost) };
                    last_rx = Instant::now();
                    match frame? {
                        Message::Binary(b) => match codec::decode(&b) {
                            Some(Inbound::Batch(batch)) => {
                                for m in batch.messages {
                                    let Some(ev) = to_event(m) else { continue };
                                    if let SessionEvent::Active(a) = ev {
                                        info!(device = %self.device.name, active = a, "renderer set active");
                                        *active = a;
                                    }
                                    if self.events.send(ev).await.is_err() {
                                        return Ok(End::Lost);
                                    }
                                }
                            }
                            Some(Inbound::Error(raw)) => {
                                warn!(raw = %hex(&raw), "qconnect server error");
                            }
                            Some(Inbound::Disconnect) => {
                                warn!("qconnect server asked to disconnect");
                                return Ok(End::Lost);
                            }
                            Some(Inbound::Other(kind)) => debug!(kind, "qconnect frame ignored"),
                            None => debug!(len = b.len(), "undecodable qconnect frame"),
                        },
                        Message::Close(c) => {
                            warn!(close = ?c, "qconnect closed by server");
                            return Ok(End::Lost);
                        }
                        _ => {}
                    }
                }
                out = self.outgoing.recv() => {
                    let Some(m) = out else { return Ok(End::Lost) };
                    ws.send(Message::Binary(enc.batch(vec![m]).into())).await?;
                }
                _ = ping.tick() => {
                    if last_rx.elapsed() > RX_TIMEOUT {
                        warn!("qconnect silent for 30 s, reconnecting");
                        return Ok(End::Lost);
                    }
                    ws.send(Message::Ping(Default::default())).await?;
                }
                r = self.tokens.changed() => {
                    if r.is_err() { return Ok(End::Lost); }
                    info!("qobuz app selected this speaker again, reconnecting");
                    ws.close(None).await.ok();
                    return Ok(End::Reselected);
                }
            }
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_active_without_bool_means_inactive() {
        let m = pb::QConnectMessage {
            message_type: Some(msg::SRVR_RNDR_SET_ACTIVE),
            srvr_rndr_set_active: Some(pb::SrvrRndrSetActive { active: None }),
            ..Default::default()
        };
        assert!(matches!(to_event(m), Some(SessionEvent::Active(false))));
    }

    #[test]
    fn max_quality_maps_to_format_id() {
        let m = pb::QConnectMessage {
            message_type: Some(msg::SRVR_RNDR_SET_MAX_AUDIO_QUALITY),
            srvr_rndr_set_max_audio_quality: Some(pb::SrvrRndrSetMaxAudioQuality {
                max_audio_quality: Some(3),
            }),
            ..Default::default()
        };
        assert!(matches!(to_event(m), Some(SessionEvent::SetMaxQuality(7))));
    }

    #[test]
    fn unknown_messages_are_ignored() {
        let m = pb::QConnectMessage {
            message_type: Some(90),
            ..Default::default()
        };
        assert!(to_event(m).is_none());
    }
}
