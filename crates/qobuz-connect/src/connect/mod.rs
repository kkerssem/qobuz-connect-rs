//! Qobuz Connect: discovery by the app and the websocket session with the
//! Qobuz cloud.

pub mod codec;
pub mod discovery;
pub mod session;

use qconnect_proto as pb;
use uuid::Uuid;

/// The icon the app shows (`DeviceType` in the protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DeviceType {
    Speaker,
    Streamer,
    Tv,
    Soundbar,
    Computer,
    Headphones,
}

impl DeviceType {
    pub fn name(self) -> &'static str {
        match self {
            Self::Speaker => "SPEAKER",
            Self::Streamer => "STREAMER",
            Self::Tv => "TV",
            Self::Soundbar => "SOUNDBAR",
            Self::Computer => "COMPUTER",
            Self::Headphones => "HEADPHONES",
        }
    }

    pub fn wire(self) -> i32 {
        match self {
            Self::Speaker => 1,
            Self::Streamer => 2,
            Self::Tv => 3,
            Self::Soundbar => 4,
            Self::Computer => 5,
            Self::Headphones => 8,
        }
    }
}

/// One virtual speaker as the app sees it.
#[derive(Debug, Clone)]
pub struct Device {
    pub name: String,
    pub uuid: Uuid,
    pub device_type: DeviceType,
    /// Highest Qobuz `format_id` to ask for (5, 6, 7, 27).
    pub max_quality: u32,
    pub volume_control: bool,
}

impl Device {
    #[cfg(test)]
    pub fn for_test(name: &str) -> Self {
        Self {
            name: name.into(),
            uuid: Uuid::from_bytes([9; 16]),
            device_type: DeviceType::Speaker,
            max_quality: 27,
            volume_control: true,
        }
    }
}

/// What the app hands over in `connect-to-qconnect`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectTokens {
    pub session_id: String,
    pub jwt: String,
    /// Expiry, epoch seconds.
    pub exp: u64,
    pub endpoint: String,
}

/// From the session task to the player, in wire order.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// Joined the session; wait for `Active` before reporting.
    Connected,
    Disconnected,
    Active(bool),
    SetState(pb::SrvrRndrSetState),
    SetVolume {
        volume: Option<u32>,
        delta: Option<i32>,
    },
    SetMaxQuality(u32),
}
