//! What the web page shows about the player: a snapshot the player task
//! publishes on every change and the web server reads.

use serde::Serialize;

/// The link to the Qobuz cloud, as the player sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// No app has picked this speaker since it started.
    Waiting,
    Connected,
    /// Was connected; the session task is reconnecting.
    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Track {
    pub track_id: u32,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub art_url: String,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub link: Link,
    /// The app plays on this speaker (not on another one in the session).
    pub active: bool,
    /// stopped, loading, playing or paused.
    pub state: &'static str,
    pub track: Option<Track>,
    /// The stream being played, e.g. "Hi-Res FLAC 24-bit / 96 kHz".
    pub quality: Option<String>,
    pub position_ms: u32,
    /// When `position_ms` was true (epoch ms); it advances from there while playing.
    pub position_at_ms: u64,
    /// Highest quality asked of Qobuz (the app can change it).
    pub max_quality: String,
}

impl Status {
    pub fn new(max_quality: u32) -> Self {
        Self {
            link: Link::Waiting,
            active: false,
            state: "stopped",
            track: None,
            quality: None,
            position_ms: 0,
            position_at_ms: 0,
            max_quality: max_quality_label(max_quality).into(),
        }
    }
}

/// The Qobuz format ids the speaker can be limited to.
pub fn max_quality_label(format_id: u32) -> &'static str {
    match format_id {
        5 => "MP3 320 kbps",
        6 => "CD, 16-bit / 44.1 kHz",
        7 => "Hi-Res, up to 24-bit / 96 kHz",
        27 => "Hi-Res, up to 24-bit / 192 kHz",
        _ => "unknown",
    }
}

/// The stream Qobuz handed out, in words.
pub fn quality_label(format_id: u32, sample_rate_hz: u32, bit_depth: u32) -> String {
    if format_id == 5 {
        return "MP3 320 kbps".into();
    }
    if sample_rate_hz == 0 || bit_depth == 0 {
        return "FLAC".into();
    }
    let khz = if sample_rate_hz.is_multiple_of(1000) {
        format!("{}", sample_rate_hz / 1000)
    } else {
        format!("{:.1}", sample_rate_hz as f64 / 1000.0)
    };
    let kind = if bit_depth > 16 || sample_rate_hz > 48_000 {
        "Hi-Res"
    } else {
        "CD"
    };
    format!("{kind} FLAC {bit_depth}-bit / {khz} kHz")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_quality_in_words() {
        assert_eq!(quality_label(6, 44_100, 16), "CD FLAC 16-bit / 44.1 kHz");
        assert_eq!(quality_label(7, 96_000, 24), "Hi-Res FLAC 24-bit / 96 kHz");
        assert_eq!(
            quality_label(27, 192_000, 24),
            "Hi-Res FLAC 24-bit / 192 kHz"
        );
        assert_eq!(
            quality_label(7, 88_200, 24),
            "Hi-Res FLAC 24-bit / 88.2 kHz"
        );
        assert_eq!(quality_label(5, 44_100, 16), "MP3 320 kbps");
        assert_eq!(quality_label(6, 0, 0), "FLAC");
    }

    #[test]
    fn max_quality_in_words() {
        assert_eq!(max_quality_label(27), "Hi-Res, up to 24-bit / 192 kHz");
        assert_eq!(max_quality_label(6), "CD, 16-bit / 44.1 kHz");
        assert_eq!(max_quality_label(3), "unknown");
    }
}
