//! Qobuz Connect websocket frames.
//!
//! A frame is `[type: u8][length: varint][protobuf]`. `PAYLOAD` frames carry a
//! `QConnectBatch` of `QConnectMessage`s. Port of `connect/protocol.py` in
//! qobuz-proxy.

use prost::Message;
use qconnect_proto as pb;

/// Outer envelope frame types.
pub mod frame {
    pub const AUTHENTICATE: u8 = 1;
    pub const SUBSCRIBE: u8 = 2;
    pub const PAYLOAD: u8 = 6;
    pub const ERROR: u8 = 9;
    pub const DISCONNECT: u8 = 10;
}

/// `QConnectMessage.messageType` values used by a renderer.
pub mod msg {
    pub const RNDR_SRVR_JOIN_SESSION: i32 = 21;
    pub const RNDR_SRVR_STATE_UPDATED: i32 = 23;
    pub const RNDR_SRVR_RENDERER_ACTION: i32 = 24;
    pub const RNDR_SRVR_VOLUME_CHANGED: i32 = 25;
    pub const RNDR_SRVR_FILE_AUDIO_QUALITY_CHANGED: i32 = 26;
    pub const SRVR_RNDR_SET_STATE: i32 = 41;
    pub const SRVR_RNDR_SET_VOLUME: i32 = 42;
    pub const SRVR_RNDR_SET_ACTIVE: i32 = 43;
    pub const SRVR_RNDR_SET_MAX_AUDIO_QUALITY: i32 = 44;
}

/// `QCloudProto.QP_QCONNECT`.
const QP_QCONNECT: u32 = 1;

/// `RndrSrvrJoinSession.reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinReason {
    /// The app selected this speaker (discovery connect request).
    ControllerRequest = 1,
    /// Transport reconnect.
    Reconnection = 2,
}

/// Qobuz `format_id` → protocol audio quality (1 MP3, 2 lossless, 3 hi-res ≤96k, 4 hi-res ≤192k).
pub fn quality_to_protocol(format_id: u32) -> i32 {
    match format_id {
        5 => 1,
        6 => 2,
        7 => 3,
        _ => 4,
    }
}

/// Protocol audio quality → Qobuz `format_id`.
pub fn protocol_to_quality(q: i32) -> u32 {
    match q {
        1 => 5,
        2 => 6,
        3 => 7,
        _ => 27,
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Encodes outgoing frames. Envelope `msgId` and batch `messagesId` are
/// separate counters; the server closes a connection whose envelope ids go
/// backwards or jump (error 1003), so one encoder lives as long as the speaker
/// and every frame is encoded right before it is sent.
#[derive(Debug)]
pub struct Encoder {
    device_uuid: [u8; 16],
    msg_id: u32,
    batch_id: i32,
}

impl Encoder {
    pub fn new(device_uuid: [u8; 16]) -> Self {
        Self {
            device_uuid,
            msg_id: 0,
            batch_id: 0,
        }
    }

    fn next_msg_id(&mut self) -> u32 {
        self.msg_id += 1;
        self.msg_id
    }

    pub fn authenticate(&mut self, jwt: &str) -> Vec<u8> {
        let m = pb::Authenticate {
            msg_id: Some(self.next_msg_id()),
            msg_date: Some(now_ms()),
            jwt: Some(jwt.to_string()),
        };
        pack_frame(frame::AUTHENTICATE, &m.encode_to_vec())
    }

    pub fn subscribe(&mut self, session_uuid: &[u8; 16]) -> Vec<u8> {
        let m = pb::Subscribe {
            msg_id: Some(self.next_msg_id()),
            msg_date: Some(now_ms()),
            proto: Some(QP_QCONNECT),
            channels: vec![session_uuid.to_vec()],
        };
        pack_frame(frame::SUBSCRIBE, &m.encode_to_vec())
    }

    /// Wraps messages in a `QConnectBatch` inside a `PAYLOAD` frame.
    pub fn batch(&mut self, messages: Vec<pb::QConnectMessage>) -> Vec<u8> {
        self.batch_id += 1;
        let batch = pb::QConnectBatch {
            messages_time: Some(now_ms()),
            messages_id: Some(self.batch_id),
            messages,
        };
        let m = pb::Payload {
            msg_id: Some(self.next_msg_id()),
            msg_date: Some(now_ms()),
            proto: Some(QP_QCONNECT),
            src: Some(self.device_uuid.to_vec()),
            dests: vec![],
            payload: Some(batch.encode_to_vec()),
        };
        pack_frame(frame::PAYLOAD, &m.encode_to_vec())
    }
}

pub fn pack_frame(kind: u8, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 6);
    out.push(kind);
    let mut len = data.len();
    while len > 0x7f {
        out.push(((len & 0x7f) as u8) | 0x80);
        len >>= 7;
    }
    out.push(len as u8);
    out.extend_from_slice(data);
    out
}

/// Splits a frame into its type and body. `None` when truncated.
pub fn unpack_frame(data: &[u8]) -> Option<(u8, &[u8])> {
    let (&kind, rest) = data.split_first()?;
    let mut len: usize = 0;
    let mut shift = 0;
    for (i, &b) in rest.iter().enumerate() {
        if shift > 28 {
            return None;
        }
        len |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 {
            let body = rest.get(i + 1..i + 1 + len)?;
            return Some((kind, body));
        }
        shift += 7;
    }
    None
}

/// A decoded inbound frame.
#[derive(Debug)]
pub enum Inbound {
    Batch(pb::QConnectBatch),
    /// Server error; the schema is not pinned down yet, so the raw body is kept.
    Error(Vec<u8>),
    Disconnect,
    Other(u8),
}

pub fn decode(data: &[u8]) -> Option<Inbound> {
    let (kind, body) = unpack_frame(data)?;
    Some(match kind {
        frame::PAYLOAD => {
            let p = pb::Payload::decode(body).ok()?;
            let batch = pb::QConnectBatch::decode(p.payload.unwrap_or_default().as_slice()).ok()?;
            Inbound::Batch(batch)
        }
        frame::ERROR => Inbound::Error(body.to_vec()),
        frame::DISCONNECT => Inbound::Disconnect,
        other => Inbound::Other(other),
    })
}

/// What the speaker tells the session when it joins.
#[derive(Debug, Clone)]
pub struct JoinInfo<'a> {
    pub device_uuid: [u8; 16],
    pub session_uuid: [u8; 16],
    pub friendly_name: &'a str,
    pub device_type: i32,
    pub max_quality: u32,
    pub volume_control: bool,
    pub is_active: bool,
    pub reason: JoinReason,
}

pub fn join_session(j: &JoinInfo<'_>) -> pb::QConnectMessage {
    let device_info = pb::DeviceInfo {
        device_uuid: Some(j.device_uuid.to_vec()),
        friendly_name: Some(j.friendly_name.to_string()),
        brand: Some("qobuz-connect-rs".into()),
        model: Some("Rust".into()),
        r#type: Some(j.device_type),
        software_version: Some(concat!("rs-", env!("CARGO_PKG_VERSION")).into()),
        capabilities: Some(pb::DeviceCapabilities {
            min_audio_quality: Some(1),
            max_audio_quality: Some(quality_to_protocol(j.max_quality)),
            // 2 = the controller sets the volume, 1 = fixed on the device.
            volume_remote_control: Some(if j.volume_control { 2 } else { 1 }),
        }),
        ..Default::default()
    };
    pb::QConnectMessage {
        message_type: Some(msg::RNDR_SRVR_JOIN_SESSION),
        rndr_srvr_join_session: Some(pb::RndrSrvrJoinSession {
            session_uuid: Some(j.session_uuid.to_vec()),
            device_info: Some(device_info),
            reason: Some(j.reason as i32),
            initial_state: None,
            is_active: Some(j.is_active),
        }),
        ..Default::default()
    }
}

/// `PlayingState` wire values.
pub mod playing {
    pub const STOPPED: i32 = 1;
    pub const PLAYING: i32 = 2;
    pub const PAUSED: i32 = 3;
}

/// `BufferState` wire values.
pub mod buffer {
    pub const BUFFERING: i32 = 1;
    pub const OK: i32 = 2;
}

/// One renderer state report (`RNDR_SRVR_STATE_UPDATED`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateReport {
    pub playing_state: i32,
    pub buffer_state: i32,
    /// Position in ms, measured at `position_timestamp_ms` (epoch ms). The app
    /// extrapolates `value + (now - timestamp)` while playing.
    pub position_ms: u32,
    pub position_timestamp_ms: u64,
    pub duration_ms: u32,
    pub queue_item_id: i32,
    pub queue_version: (u64, i32),
}

pub fn state_updated(r: &StateReport) -> pb::QConnectMessage {
    pb::QConnectMessage {
        message_type: Some(msg::RNDR_SRVR_STATE_UPDATED),
        rndr_srvr_state_updated: Some(pb::RndrSrvrStateUpdated {
            state: Some(pb::QueueRendererState {
                playing_state: Some(r.playing_state),
                buffer_state: Some(r.buffer_state),
                current_position: Some(pb::Position {
                    timestamp: Some(r.position_timestamp_ms),
                    value: Some(r.position_ms),
                }),
                duration: Some(r.duration_ms),
                queue_version: Some(pb::QueueVersion {
                    major: Some(r.queue_version.0),
                    minor: Some(r.queue_version.1),
                }),
                current_queue_item_id: Some(r.queue_item_id),
                next_queue_item_id: None,
            }),
        }),
        ..Default::default()
    }
}

/// `RndrSrvrRendererAction.action`: move the queue to its next item.
pub const ACTION_NEXT: i32 = 2;

/// Asks the server to advance the queue (the official web client's NEXT).
pub fn renderer_action_next() -> pb::QConnectMessage {
    pb::QConnectMessage {
        message_type: Some(msg::RNDR_SRVR_RENDERER_ACTION),
        rndr_srvr_renderer_action: Some(pb::RndrSrvrRendererAction {
            seek_position: None,
            action: Some(ACTION_NEXT),
        }),
        ..Default::default()
    }
}

pub fn volume_changed(volume: u32) -> pb::QConnectMessage {
    pb::QConnectMessage {
        message_type: Some(msg::RNDR_SRVR_VOLUME_CHANGED),
        rndr_srvr_volume_changed: Some(pb::RndrSrvrVolumeChanged {
            volume: Some(volume),
        }),
        ..Default::default()
    }
}

pub fn file_audio_quality_changed(
    format_id: u32,
    sampling_rate: u32,
    bit_depth: u32,
) -> pb::QConnectMessage {
    pb::QConnectMessage {
        message_type: Some(msg::RNDR_SRVR_FILE_AUDIO_QUALITY_CHANGED),
        rndr_srvr_file_audio_quality_changed: Some(pb::RndrSrvrFileAudioQualityChanged {
            sampling_rate: Some(sampling_rate as i32),
            bit_depth: Some(bit_depth as i32),
            nb_channels: Some(2),
            audio_quality: Some(quality_to_protocol(format_id)),
        }),
        ..Default::default()
    }
}

/// The app sends all-ones ids for "no item" (empty queue, no next track).
pub fn is_sentinel(item: &pb::QueueTrackRef) -> bool {
    item.track_id == Some(u32::MAX) || item.queue_item_id == Some(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_short_and_long() {
        for len in [0usize, 1, 127, 128, 300, 70_000] {
            let data = vec![0xab; len];
            let f = pack_frame(frame::PAYLOAD, &data);
            let (kind, body) = unpack_frame(&f).unwrap();
            assert_eq!(kind, frame::PAYLOAD);
            assert_eq!(body, &data[..]);
        }
    }

    #[test]
    fn varint_length_matches_python_layout() {
        // 300 = 0b1_0010_1100 → 0xac 0x02
        let f = pack_frame(2, &[0; 300]);
        assert_eq!(&f[..3], &[2, 0xac, 0x02]);
    }

    #[test]
    fn truncated_frame_is_rejected() {
        let mut f = pack_frame(frame::PAYLOAD, &[1, 2, 3]);
        f.pop();
        assert!(unpack_frame(&f).is_none());
        assert!(unpack_frame(&[]).is_none());
    }

    #[test]
    fn envelope_ids_increase_across_frame_kinds() {
        let mut e = Encoder::new([7; 16]);
        let a = e.authenticate("jwt");
        let s = e.subscribe(&[1; 16]);
        let p = e.batch(vec![volume_changed(10)]);
        let id = |f: &[u8]| {
            let (k, b) = unpack_frame(f).unwrap();
            match k {
                frame::AUTHENTICATE => pb::Authenticate::decode(b).unwrap().msg_id,
                frame::SUBSCRIBE => pb::Subscribe::decode(b).unwrap().msg_id,
                _ => pb::Payload::decode(b).unwrap().msg_id,
            }
        };
        assert_eq!((id(&a), id(&s), id(&p)), (Some(1), Some(2), Some(3)));
    }

    #[test]
    fn payload_decodes_back_to_batch() {
        let mut e = Encoder::new([7; 16]);
        let f = e.batch(vec![volume_changed(42)]);
        let Some(Inbound::Batch(b)) = decode(&f) else {
            panic!("not a batch")
        };
        assert_eq!(b.messages_id, Some(1));
        assert_eq!(
            b.messages[0]
                .rndr_srvr_volume_changed
                .as_ref()
                .unwrap()
                .volume,
            Some(42)
        );
    }

    #[test]
    fn join_session_carries_quality_and_activation() {
        let m = join_session(&JoinInfo {
            device_uuid: [1; 16],
            session_uuid: [2; 16],
            friendly_name: "Living",
            device_type: 1,
            max_quality: 7,
            volume_control: true,
            is_active: true,
            reason: JoinReason::ControllerRequest,
        });
        let j = m.rndr_srvr_join_session.unwrap();
        assert_eq!(j.reason, Some(1));
        assert_eq!(j.is_active, Some(true));
        let caps = j.device_info.unwrap().capabilities.unwrap();
        assert_eq!(caps.max_audio_quality, Some(3));
        assert_eq!(caps.volume_remote_control, Some(2));
    }

    #[test]
    fn next_action_shape() {
        let m = renderer_action_next();
        assert_eq!(m.message_type, Some(24));
        assert_eq!(m.rndr_srvr_renderer_action.unwrap().action, Some(2));
    }

    #[test]
    fn quality_maps_both_ways() {
        for q in [5, 6, 7, 27] {
            assert_eq!(protocol_to_quality(quality_to_protocol(q)), q);
        }
    }

    #[test]
    fn sentinel_detection() {
        let none = pb::QueueTrackRef {
            queue_item_id: Some(u64::MAX),
            track_id: Some(u32::MAX),
            context_uuid: None,
        };
        let real = pb::QueueTrackRef {
            queue_item_id: Some(3),
            track_id: Some(12345),
            context_uuid: None,
        };
        assert!(is_sentinel(&none));
        assert!(!is_sentinel(&real));
    }
}
