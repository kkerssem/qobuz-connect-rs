//! Plays what the Qobuz cloud asks for on one UPnP renderer and reports state
//! back. Port of the parts of `playback/player.py`, `command_handler.py`,
//! `state_reporter.py` and `volume_handler.py` the first slice needs.
//!
//! One task owns the renderer. Session events arrive in wire order; the
//! renderer is polled every second and state goes out every 5 s while playing
//! and on every change.

use std::sync::Arc;
use std::time::{Duration, Instant};

use qconnect_proto as pb;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::connect::SessionEvent;
use crate::connect::codec::{self, StateReport, buffer, playing};
use crate::qobuz::{Qobuz, TrackMeta};
use crate::relay::Relay;
use crate::upnp::{self, Renderer, TransportState};

const HEARTBEAT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(1);
/// A seek request closer than this to where we are is ignored (the app
/// echoes our own position back in SET_STATE).
const SEEK_TOLERANCE_MS: u32 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Loading,
    Playing,
    Paused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item {
    pub queue_item_id: u64,
    pub track_id: u32,
}

impl Item {
    fn from_ref(r: &pb::QueueTrackRef) -> Option<Self> {
        if codec::is_sentinel(r) {
            return None;
        }
        Some(Self {
            // The first queue item has id 0, and the app leaves a zero out of
            // the message (qobuz-proxy reads the proto default, 0).
            queue_item_id: r.queue_item_id.unwrap_or(0),
            track_id: r.track_id?,
        })
    }
}

/// What a SET_STATE asks the renderer to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    /// Load a different track; start it now or just remember it.
    Load {
        item: Item,
        start_ms: u32,
        play: bool,
    },
    /// Same track: optional seek, then an optional transport change.
    Control {
        seek_ms: Option<u32>,
        playing_state: Option<i32>,
    },
}

/// Pure SET_STATE → action, given what is loaded and where it is.
pub fn decide(current: Option<Item>, position_ms: u32, s: &pb::SrvrRndrSetState) -> Decision {
    let target = s.current_queue_item.as_ref();
    if s.playing_state == Some(playing::PLAYING) && target.is_some_and(codec::is_sentinel) {
        // Play on an empty queue: nothing to play.
        return Decision::Nothing;
    }
    if let Some(item) = target.and_then(Item::from_ref)
        && current != Some(item)
    {
        return Decision::Load {
            item,
            start_ms: s.current_position.unwrap_or(0),
            play: !matches!(s.playing_state, Some(playing::PAUSED | playing::STOPPED)),
        };
    }
    if current.is_none() {
        return Decision::Nothing;
    }
    let seek_ms = s
        .current_position
        .filter(|p| p.abs_diff(position_ms) > SEEK_TOLERANCE_MS);
    if seek_ms.is_none() && s.playing_state.is_none() {
        return Decision::Nothing;
    }
    Decision::Control {
        seek_ms,
        playing_state: s.playing_state,
    }
}

/// The wire report for a player state.
pub fn report(
    state: State,
    position_ms: u32,
    position_ts: u64,
    now_ms: u64,
    duration_ms: u32,
    item: Option<Item>,
    queue_version: (u64, i32),
) -> StateReport {
    let (playing_state, buffer_state) = match state {
        // Between tracks, not stopped: the app pauses a renderer that says STOPPED.
        State::Loading => (playing::PLAYING, buffer::BUFFERING),
        State::Playing => (playing::PLAYING, buffer::OK),
        State::Paused => (playing::PAUSED, buffer::OK),
        State::Stopped => (playing::STOPPED, buffer::OK),
    };
    let (position_ms, position_timestamp_ms) = if state == State::Playing {
        (position_ms, position_ts)
    } else {
        (position_ms, now_ms)
    };
    StateReport {
        playing_state,
        buffer_state,
        position_ms,
        position_timestamp_ms,
        duration_ms,
        queue_item_id: item.map_or(0, |i| i.queue_item_id as i32),
        queue_version,
    }
}

pub struct Player {
    renderer: Renderer,
    qobuz: Arc<Qobuz>,
    relay: Relay,
    out: mpsc::Sender<pb::QConnectMessage>,
    max_quality: u32,
    active: bool,
    queue_version: (u64, i32),
    state: State,
    current: Option<Item>,
    /// The current item is set on the renderer (not just remembered paused).
    on_renderer: bool,
    duration_ms: u32,
    next: Option<Item>,
    position_ms: u32,
    position_ts: u64,
    volume: u32,
    seen_playing: bool,
    loaded_at: Instant,
    paused_stop_polls: u8,
}

impl Player {
    pub fn new(
        renderer: Renderer,
        qobuz: Arc<Qobuz>,
        relay: Relay,
        out: mpsc::Sender<pb::QConnectMessage>,
        max_quality: u32,
    ) -> Self {
        Self {
            renderer,
            qobuz,
            relay,
            out,
            max_quality,
            active: false,
            queue_version: (0, 0),
            state: State::Stopped,
            current: None,
            on_renderer: false,
            duration_ms: 0,
            next: None,
            position_ms: 0,
            position_ts: codec::now_ms(),
            volume: 0,
            seen_playing: false,
            loaded_at: Instant::now(),
            paused_stop_polls: 0,
        }
    }

    pub async fn run(mut self, mut events: mpsc::Receiver<SessionEvent>) {
        let mut poll = tokio::time::interval(POLL);
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(ev) => self.handle(ev).await,
                    None => return,
                },
                _ = poll.tick() => {
                    if matches!(self.state, State::Playing | State::Paused) && self.on_renderer {
                        self.poll().await;
                    }
                }
                _ = heartbeat.tick() => {
                    if self.state == State::Playing {
                        self.send_state().await;
                    }
                }
            }
        }
    }

    fn position_now(&self) -> u32 {
        if self.state == State::Playing {
            let since = codec::now_ms().saturating_sub(self.position_ts);
            self.position_ms.saturating_add(since as u32)
        } else {
            self.position_ms
        }
    }

    fn set_position(&mut self, ms: u32) {
        self.position_ms = ms;
        self.position_ts = codec::now_ms();
    }

    async fn handle(&mut self, ev: SessionEvent) {
        match ev {
            SessionEvent::Connected | SessionEvent::Disconnected => self.active = false,
            SessionEvent::Active(true) => {
                self.active = true;
                if let Ok(Some(v)) = self.renderer.volume().await {
                    self.volume = v;
                }
                self.send(codec::volume_changed(self.volume)).await;
                self.send_state().await;
            }
            SessionEvent::Active(false) => {
                if self.active && matches!(self.state, State::Playing | State::Loading) {
                    self.renderer.stop().await.ok();
                }
                self.active = false;
                self.state = State::Stopped;
                info!("renderer deactivated");
            }
            SessionEvent::SetState(s) => {
                if self.active {
                    self.set_state(s).await;
                } else {
                    debug!("set_state ignored: renderer not active");
                }
            }
            SessionEvent::SetVolume { volume, delta } => {
                let target = match (volume, delta) {
                    (Some(v), _) => v,
                    (None, Some(d)) => (self.volume as i64 + d as i64).clamp(0, 100) as u32,
                    (None, None) => return,
                };
                match self.renderer.set_volume(target).await {
                    Ok(()) => self.volume = target.min(100),
                    Err(e) => warn!(error = %e, "set volume failed"),
                }
                self.send(codec::volume_changed(self.volume)).await;
            }
            SessionEvent::SetMaxQuality(q) => {
                info!(
                    format_id = q,
                    "max quality changed, applies from the next track"
                );
                self.max_quality = q;
            }
        }
    }

    async fn set_state(&mut self, s: pb::SrvrRndrSetState) {
        if let Some(v) = &s.queue_version {
            self.queue_version = (v.major.unwrap_or(0), v.minor.unwrap_or(0));
        }
        self.next = s.next_queue_item.as_ref().and_then(Item::from_ref);
        let decision = decide(self.current, self.position_now(), &s);
        debug!(state = ?s, decision = ?decision, "set_state");
        match decision {
            Decision::Nothing => {}
            Decision::Load {
                item,
                start_ms,
                play: true,
            } => self.start(item, start_ms).await,
            Decision::Load { item, start_ms, .. } => {
                // Remember it; it goes to the renderer on play.
                self.current = Some(item);
                self.on_renderer = false;
                self.duration_ms = 0;
                if self.state == State::Playing {
                    self.renderer.stop().await.ok();
                }
                self.state = if s.playing_state == Some(playing::STOPPED) {
                    State::Stopped
                } else {
                    State::Paused
                };
                self.set_position(start_ms);
                self.send_state().await;
            }
            Decision::Control {
                seek_ms,
                playing_state,
            } => {
                if let Some(p) = seek_ms {
                    if self.on_renderer
                        && let Err(e) = self.renderer.seek(p).await
                    {
                        warn!(error = %e, "seek failed");
                    }
                    self.set_position(p);
                }
                match playing_state {
                    Some(playing::PLAYING) if !self.on_renderer => {
                        if let Some(item) = self.current {
                            self.start(item, self.position_ms).await;
                            return;
                        }
                    }
                    Some(playing::PLAYING) if self.state != State::Playing => {
                        match self.renderer.play().await {
                            Ok(()) => {
                                self.state = State::Playing;
                                let p = self.position_ms;
                                self.set_position(p);
                            }
                            Err(e) => warn!(error = %e, "resume failed"),
                        }
                    }
                    Some(playing::PAUSED) if self.state == State::Playing => {
                        let p = self.position_now();
                        match self.renderer.pause().await {
                            Ok(()) => {
                                self.state = State::Paused;
                                self.set_position(p);
                            }
                            Err(e) => warn!(error = %e, "pause failed"),
                        }
                    }
                    Some(playing::STOPPED) if self.state != State::Stopped => {
                        self.renderer.stop().await.ok();
                        self.state = State::Stopped;
                        self.on_renderer = false;
                    }
                    _ => {}
                }
                self.send_state().await;
            }
        }
    }

    /// Fetch the stream, hand it to the renderer, start it.
    async fn start(&mut self, item: Item, start_ms: u32) {
        self.current = Some(item);
        self.on_renderer = false;
        self.state = State::Loading;
        self.set_position(start_ms);
        self.send_state().await;
        match self.load(item, start_ms).await {
            Ok(()) => {
                self.on_renderer = true;
                self.state = State::Playing;
                self.seen_playing = false;
                self.loaded_at = Instant::now();
                self.paused_stop_polls = 0;
                self.set_position(start_ms);
            }
            Err(e) => {
                warn!(track_id = item.track_id, error = %e, "could not start track");
                self.state = State::Stopped;
            }
        }
        self.send_state().await;
    }

    async fn load(&mut self, item: Item, start_ms: u32) -> anyhow::Result<()> {
        let (file, meta) = tokio::join!(
            self.qobuz.file_url(item.track_id, self.max_quality),
            self.qobuz.track(item.track_id)
        );
        let file = file?;
        let meta = meta.unwrap_or_else(|e| {
            warn!(track_id = item.track_id, error = %e, "no track metadata");
            TrackMeta {
                title: format!("Track {}", item.track_id),
                ..Default::default()
            }
        });
        self.duration_ms = meta.duration_ms;
        let url = self
            .relay
            .register(item.track_id, &file.url, &file.mime_type)
            .await;
        let didl = upnp::didl(
            &url,
            &upnp::DidlTrack {
                title: &meta.title,
                artist: &meta.artist,
                album: &meta.album,
                art_url: &meta.art_url,
                duration_ms: meta.duration_ms,
                mime: &file.mime_type,
                sample_rate: file.sampling_rate_hz,
                bit_depth: file.bit_depth,
            },
        );
        info!(
            track_id = item.track_id,
            artist = %meta.artist,
            title = %meta.title,
            format_id = file.format_id,
            rate = file.sampling_rate_hz,
            bits = file.bit_depth,
            "playing"
        );
        self.renderer.set_uri(&url, &didl).await?;
        self.renderer.play().await?;
        if start_ms > SEEK_TOLERANCE_MS {
            // Most renderers refuse Seek while still TRANSITIONING.
            for _ in 0..20 {
                if self.renderer.transport_state().await.ok() == Some(TransportState::Playing) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            if let Err(e) = self.renderer.seek(start_ms).await {
                warn!(error = %e, "start seek failed");
            }
        }
        self.send(codec::file_audio_quality_changed(
            file.format_id,
            file.sampling_rate_hz,
            file.bit_depth,
        ))
        .await;
        Ok(())
    }

    async fn poll(&mut self) {
        let ts = match self.renderer.transport_state().await {
            Ok(t) => t,
            Err(e) => {
                debug!(error = %e, "renderer poll failed");
                return;
            }
        };
        match (self.state, ts) {
            (State::Playing, TransportState::Playing) => {
                self.seen_playing = true;
                if let Ok(Some(p)) = self.renderer.position().await {
                    self.set_position(p);
                }
            }
            (State::Playing, TransportState::Paused) => {
                info!("renderer paused outside qobuz");
                let p = self.position_now();
                self.state = State::Paused;
                self.set_position(p);
                self.send_state().await;
            }
            (State::Playing, TransportState::Stopped | TransportState::NoMedia) => {
                if self.seen_playing || self.loaded_at.elapsed() > Duration::from_secs(15) {
                    self.track_ended().await;
                }
            }
            (State::Paused, TransportState::Playing) => {
                info!("renderer resumed outside qobuz");
                self.state = State::Playing;
                if let Ok(Some(p)) = self.renderer.position().await {
                    self.set_position(p);
                }
                self.send_state().await;
            }
            (State::Paused, TransportState::Stopped | TransportState::NoMedia) => {
                // One bad poll must not end a paused listen.
                self.paused_stop_polls += 1;
                if self.paused_stop_polls >= 3 {
                    self.state = State::Stopped;
                    self.on_renderer = false;
                    self.set_position(0);
                    self.send_state().await;
                }
            }
            _ => self.paused_stop_polls = 0,
        }
    }

    async fn track_ended(&mut self) {
        info!("track ended");
        if let Some(next) = self.next.take() {
            self.start(next, 0).await;
        } else {
            self.state = State::Stopped;
            self.on_renderer = false;
            self.current = None;
            self.set_position(0);
            self.send_state().await;
        }
    }

    async fn send_state(&mut self) {
        if !self.active {
            return;
        }
        let r = report(
            self.state,
            self.position_now(),
            codec::now_ms(),
            codec::now_ms(),
            self.duration_ms,
            self.current,
            self.queue_version,
        );
        self.send(codec::state_updated(&r)).await;
    }

    async fn send(&self, m: pb::QConnectMessage) {
        if self.active {
            self.out.send(m).await.ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(q: u64, t: u32) -> pb::QueueTrackRef {
        pb::QueueTrackRef {
            queue_item_id: Some(q),
            track_id: Some(t),
            context_uuid: None,
        }
    }

    fn set_state(
        state: Option<i32>,
        pos: Option<u32>,
        cur: Option<pb::QueueTrackRef>,
    ) -> pb::SrvrRndrSetState {
        pb::SrvrRndrSetState {
            playing_state: state,
            current_position: pos,
            queue_version: None,
            current_queue_item: cur,
            next_queue_item: None,
        }
    }

    #[test]
    fn first_item_without_queue_item_id_loads() {
        // Queue item 0 arrives with the id left out.
        let first = pb::QueueTrackRef {
            queue_item_id: None,
            track_id: Some(100),
            context_uuid: None,
        };
        let d = decide(
            None,
            0,
            &set_state(Some(playing::PLAYING), Some(0), Some(first)),
        );
        assert_eq!(
            d,
            Decision::Load {
                item: Item {
                    queue_item_id: 0,
                    track_id: 100
                },
                start_ms: 0,
                play: true
            }
        );
    }

    const A: Item = Item {
        queue_item_id: 1,
        track_id: 100,
    };

    #[test]
    fn new_track_with_play_loads_and_plays() {
        let d = decide(None, 0, &set_state(Some(2), Some(0), Some(item(1, 100))));
        assert_eq!(
            d,
            Decision::Load {
                item: A,
                start_ms: 0,
                play: true
            }
        );
    }

    #[test]
    fn new_track_while_paused_is_only_remembered() {
        let d = decide(
            None,
            0,
            &set_state(Some(3), Some(5_000), Some(item(1, 100))),
        );
        assert_eq!(
            d,
            Decision::Load {
                item: A,
                start_ms: 5_000,
                play: false
            }
        );
    }

    #[test]
    fn same_track_queue_item_change_reloads() {
        // Same track at another queue position is a different item.
        let d = decide(Some(A), 0, &set_state(Some(2), None, Some(item(2, 100))));
        assert!(matches!(d, Decision::Load { .. }));
    }

    #[test]
    fn same_track_pause_and_echoed_position() {
        let d = decide(
            Some(A),
            60_000,
            &set_state(Some(3), Some(60_500), Some(item(1, 100))),
        );
        assert_eq!(
            d,
            Decision::Control {
                seek_ms: None,
                playing_state: Some(3)
            }
        );
    }

    #[test]
    fn same_track_far_position_seeks() {
        let d = decide(Some(A), 10_000, &set_state(None, Some(90_000), None));
        assert_eq!(
            d,
            Decision::Control {
                seek_ms: Some(90_000),
                playing_state: None
            }
        );
    }

    #[test]
    fn play_on_empty_queue_does_nothing() {
        let d = decide(
            Some(A),
            0,
            &set_state(Some(2), None, Some(item(u64::MAX, u32::MAX))),
        );
        assert_eq!(d, Decision::Nothing);
    }

    #[test]
    fn version_only_update_does_nothing() {
        assert_eq!(
            decide(Some(A), 0, &set_state(None, None, None)),
            Decision::Nothing
        );
        assert_eq!(
            decide(None, 0, &set_state(Some(2), None, None)),
            Decision::Nothing
        );
    }

    #[test]
    fn loading_reports_playing_buffering() {
        let r = report(State::Loading, 0, 1, 2, 0, Some(A), (3, 4));
        assert_eq!((r.playing_state, r.buffer_state), (2, 1));
        assert_eq!(r.queue_item_id, 1);
        assert_eq!(r.queue_version, (3, 4));
    }

    #[test]
    fn paused_report_freezes_position_at_now() {
        let r = report(State::Paused, 42_000, 1, 99, 180_000, None, (0, 0));
        assert_eq!(
            (r.playing_state, r.position_ms, r.position_timestamp_ms),
            (3, 42_000, 99)
        );
        let r = report(State::Playing, 42_000, 1, 99, 180_000, None, (0, 0));
        assert_eq!(r.position_timestamp_ms, 1);
    }
}
