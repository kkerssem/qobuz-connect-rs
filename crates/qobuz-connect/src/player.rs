//! Plays what the Qobuz cloud asks for on one UPnP renderer and reports state
//! back. Port of the parts of `playback/player.py`, `command_handler.py`,
//! `state_reporter.py` and `volume_handler.py` the first slice needs.
//!
//! One task owns the renderer. Session events arrive in wire order; the
//! renderer is polled every second and state goes out every 5 s while playing
//! and on every change.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use qconnect_proto as pb;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::connect::SessionEvent;
use crate::connect::codec::{self, StateReport, buffer, playing};
use crate::qobuz::{Qobuz, TrackMeta, Unavailable};
use crate::relay::Relay;
use crate::status::{self, Link, Status};
use crate::upnp::{self, Renderer, TransportState};

const HEARTBEAT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(1);
/// A seek request closer than this to where we are is ignored (the app
/// echoes our own position back in SET_STATE).
const SEEK_TOLERANCE_MS: u32 = 2_000;
/// After a seek, the renderer reopens the stream and may report PAUSED or
/// STOPPED for a few seconds (the KEF LSX: 2–3 s). Not a real pause or end.
const SEEK_GRACE: Duration = Duration::from_secs(5);
/// How long to keep retrying the seek when a track starts partway in.
const START_SEEK_WINDOW: Duration = Duration::from_secs(8);
/// How long to wait, muted, for the renderer to play from the start position.
const START_LAND_WINDOW: Duration = Duration::from_secs(6);
/// Without a pause after the start seek, trust the position after this long.
const START_TRUST_AFTER: Duration = Duration::from_millis(2_000);
/// How long to wait for the server to name the track after one Qobuz has no
/// stream for (we ask it to move on with NEXT).
const SKIP_WAIT: Duration = Duration::from_secs(10);
/// Stop after this many unplayable tracks in a row instead of asking on.
const MAX_SKIPS: u32 = 20;
/// The renderer was this close to the end of the track before it jumped back
/// to the start ...
const END_WINDOW_MS: u32 = 15_000;
/// ... and is now this close to the start: the track ended.
const RESTART_WINDOW_MS: u32 = 5_000;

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

/// A poll result to ignore: the renderer is still settling after a seek.
pub fn settling_after_seek(state: State, ts: TransportState, since_seek: Option<Duration>) -> bool {
    state == State::Playing
        && matches!(
            ts,
            TransportState::Paused | TransportState::Stopped | TransportState::NoMedia
        )
        && since_seek.is_some_and(|d| d < SEEK_GRACE)
}

/// The renderer went from the end of the track back to the start while still
/// reporting PLAYING. The KEF LSX can end a track like that instead of going
/// to STOPPED.
pub fn wrapped_to_start(last_ms: Option<u32>, now_ms: u32, duration_ms: u32) -> bool {
    duration_ms > END_WINDOW_MS
        && last_ms.is_some_and(|l| l.saturating_add(END_WINDOW_MS) >= duration_ms)
        && now_ms < RESTART_WINDOW_MS
}

/// The renderer stopped at the end of the track, not halfway: last seen
/// within the end window, or we cannot tell (no position or duration yet).
/// A stop earlier on came from outside Qobuz (another app on the speaker).
pub fn stopped_at_end(last_ms: Option<u32>, duration_ms: u32) -> bool {
    duration_ms == 0 || last_ms.is_none_or(|l| l.saturating_add(END_WINDOW_MS) >= duration_ms)
}

/// The renderer plays from (about) the start position, so it can be unmuted.
pub fn landed(ts: TransportState, position_ms: Option<u32>, start_ms: u32) -> bool {
    ts == TransportState::Playing
        && position_ms.is_some_and(|p| p.saturating_add(SEEK_TOLERANCE_MS) >= start_ms)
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

impl State {
    fn name(self) -> &'static str {
        match self {
            State::Stopped => "stopped",
            State::Loading => "loading",
            State::Playing => "playing",
            State::Paused => "paused",
        }
    }
}

/// An event that ends a wait for the renderer: the app wants something else
/// (another track, a pause, a seek) or the session changed. A `SET_STATE`
/// that only updates the queue (the app sends one right after a play) is not
/// a command: it waits until the renderer is done.
pub fn interrupts(ev: &SessionEvent) -> bool {
    match ev {
        SessionEvent::SetState(s) => {
            s.playing_state.is_some()
                || s.current_position.is_some()
                || s.current_queue_item.is_some()
        }
        SessionEvent::SetVolume { .. }
        | SessionEvent::SetMaxQuality(_)
        | SessionEvent::Active(true) => false,
        _ => true,
    }
}

pub struct Player {
    renderer: Renderer,
    events: mpsc::Receiver<SessionEvent>,
    /// Events read early (while waiting on the renderer), handled first.
    pending: VecDeque<SessionEvent>,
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
    /// Set by a seek, cleared once the renderer reports PLAYING again.
    seeked_at: Option<Instant>,
    /// The last position the renderer reported while playing this track,
    /// forgotten on a seek or a new track.
    renderer_pos: Option<u32>,
    paused_stop_polls: u8,
    /// A track Qobuz has no stream for, and when we asked the server for the
    /// next one. The app keeps seeing it as loading meanwhile.
    skipping: Option<(Item, Instant)>,
    /// Unplayable tracks in a row.
    skips: u32,
    /// For the web page.
    status: watch::Sender<Status>,
    link: Link,
    meta: Option<TrackMeta>,
    quality: Option<String>,
}

impl Player {
    pub fn new(
        renderer: Renderer,
        qobuz: Arc<Qobuz>,
        relay: Relay,
        events: mpsc::Receiver<SessionEvent>,
        out: mpsc::Sender<pb::QConnectMessage>,
        max_quality: u32,
        status: watch::Sender<Status>,
    ) -> Self {
        Self {
            renderer,
            events,
            pending: VecDeque::new(),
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
            seeked_at: None,
            renderer_pos: None,
            paused_stop_polls: 0,
            skipping: None,
            skips: 0,
            status,
            link: Link::Waiting,
            meta: None,
            quality: None,
        }
    }

    /// Hand the web page a fresh snapshot.
    fn publish(&self) {
        let track = self.current.map(|item| {
            let m = self.meta.clone().unwrap_or_default();
            status::Track {
                track_id: item.track_id,
                title: m.title,
                artist: m.artist,
                album: m.album,
                art_url: m.art_url,
                duration_ms: if self.duration_ms > 0 {
                    self.duration_ms
                } else {
                    m.duration_ms
                },
            }
        });
        let next = Status {
            link: self.link,
            active: self.active,
            state: self.state.name(),
            track,
            quality: self.quality.clone(),
            position_ms: self.position_now(),
            position_at_ms: codec::now_ms(),
            max_quality: status::max_quality_label(self.max_quality).into(),
        };
        self.status.send_if_modified(|s| {
            let changed = *s != next;
            *s = next;
            changed
        });
    }

    pub async fn run(mut self) {
        let mut poll = tokio::time::interval(POLL);
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        loop {
            if let Some(ev) = self.pending.pop_front() {
                self.handle(ev).await;
                continue;
            }
            tokio::select! {
                ev = self.events.recv() => match ev {
                    Some(ev) => self.handle(ev).await,
                    None => return,
                },
                _ = poll.tick() => {
                    self.check_skip_timeout().await;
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

    /// Reads the events that arrived meanwhile into `pending`, in order. True
    /// when one of them should cut a wait for the renderer short.
    fn interrupted(&mut self) -> bool {
        let mut cut = self.pending.iter().any(interrupts);
        while let Ok(ev) = self.events.try_recv() {
            cut |= interrupts(&ev);
            self.pending.push_back(ev);
        }
        cut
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
            SessionEvent::Connected => {
                self.active = false;
                self.link = Link::Connected;
                self.publish();
            }
            SessionEvent::Disconnected => {
                self.active = false;
                self.link = Link::Lost;
                self.publish();
            }
            SessionEvent::Active(true) => {
                self.active = true;
                // Without a volume from the renderer (none, or no
                // RenderingControl) report nothing rather than 0.
                if let Ok(Some(v)) = self.renderer.volume().await {
                    self.volume = v;
                    self.send(codec::volume_changed(v)).await;
                }
                self.send_state().await;
            }
            SessionEvent::Active(false) => {
                if self.active && matches!(self.state, State::Playing | State::Loading) {
                    self.renderer.stop().await.ok();
                }
                self.active = false;
                self.state = State::Stopped;
                // The track is no longer on the renderer: switching back must
                // reload it at the app's position, not resume a stopped
                // renderer (which restarts it from 0 and refuses Seek).
                self.on_renderer = false;
                self.seeked_at = None;
                self.skipping = None;
                self.skips = 0;
                info!("renderer deactivated");
                self.publish();
            }
            SessionEvent::SetState(s) => {
                if self.active {
                    self.set_state(s).await;
                } else {
                    debug!("set_state ignored: renderer not active");
                }
            }
            SessionEvent::SetVolume { volume, delta } => {
                if self.renderer.rendering_control.is_none() {
                    debug!("set volume ignored: renderer has no RenderingControl");
                    return;
                }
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
                self.publish();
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
                // Remember it; it goes to the renderer on play. Stop the old
                // track first: the metadata can take seconds.
                if self.state == State::Playing {
                    self.renderer.stop().await.ok();
                }
                self.current = Some(item);
                self.on_renderer = false;
                self.renderer_pos = None;
                self.duration_ms = 0;
                self.quality = None;
                self.skipping = None;
                self.skips = 0;
                self.paused_stop_polls = 0;
                self.state = if s.playing_state == Some(playing::STOPPED) {
                    State::Stopped
                } else {
                    State::Paused
                };
                self.meta = match self.qobuz.track(item.track_id).await {
                    Ok(m) => Some(m),
                    Err(e) => {
                        debug!(track_id = item.track_id, error = %e, "no track metadata");
                        None
                    }
                };
                self.set_position(start_ms);
                self.send_state().await;
            }
            Decision::Control {
                seek_ms,
                playing_state,
            } => {
                if let Some((failed, _)) = self.skipping
                    && self.current == Some(failed)
                {
                    // Still on the unplayable track: a pause or stop wins over
                    // the skip; anything else waits for the next item.
                    match playing_state {
                        Some(playing::PAUSED) => self.end_skip(State::Paused),
                        Some(playing::STOPPED) => self.end_skip(State::Stopped),
                        _ => debug!("waiting for the track after an unavailable one"),
                    }
                    self.send_state().await;
                    return;
                }
                if let Some(p) = seek_ms {
                    if self.on_renderer {
                        match self.renderer.seek(p).await {
                            Ok(()) => self.seeked_at = Some(Instant::now()),
                            Err(e) => warn!(error = %e, "seek failed"),
                        }
                        self.renderer_pos = None;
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
                                self.paused_stop_polls = 0;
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
        if self.current != Some(item) {
            self.meta = None;
        }
        self.quality = None;
        self.current = Some(item);
        self.on_renderer = false;
        self.seeked_at = None;
        self.renderer_pos = None;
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
                self.skipping = None;
                self.skips = 0;
                self.set_position(start_ms);
            }
            Err(e) if e.downcast_ref::<Unavailable>().is_some() => {
                warn!(track_id = item.track_id, error = %e, "track not available");
                self.skip_unavailable(item).await;
                return;
            }
            Err(e) => {
                warn!(track_id = item.track_id, error = %e, "could not start track");
                self.skipping = None;
                self.state = State::Stopped;
            }
        }
        self.send_state().await;
    }

    /// Qobuz has no stream for `item`: keep the app on "loading" and ask the
    /// server for the next queue item, which arrives as a SET_STATE.
    async fn skip_unavailable(&mut self, item: Item) {
        self.skips += 1;
        if self.skips > MAX_SKIPS {
            warn!(
                skips = MAX_SKIPS,
                "too many unavailable tracks in a row, stopping"
            );
            self.end_skip(State::Stopped);
            self.send_state().await;
            return;
        }
        info!(track_id = item.track_id, "asking for the next track");
        self.skipping = Some((item, Instant::now()));
        self.state = State::Loading;
        self.duration_ms = 0;
        self.set_position(0);
        self.send_state().await;
        self.send(codec::renderer_action_next()).await;
    }

    /// Leaves the unplayable track in `state`.
    fn end_skip(&mut self, state: State) {
        self.skipping = None;
        self.skips = 0;
        self.state = state;
        self.set_position(0);
    }

    /// Stops when the server never named a track after an unplayable one.
    async fn check_skip_timeout(&mut self) {
        if let Some((item, at)) = self.skipping
            && at.elapsed() > SKIP_WAIT
        {
            warn!(
                track_id = item.track_id,
                "no next track after an unavailable one, stopping"
            );
            self.end_skip(State::Stopped);
            self.send_state().await;
        }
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
        self.meta = Some(meta.clone());
        self.quality = Some(status::quality_label(
            file.format_id,
            file.sampling_rate_hz,
            file.bit_depth,
        ));
        self.publish();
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
        // A renderer left PAUSED or PLAYING (for example on a stream from a
        // previous run) can fail a new URI with ERROR_OCCURRED and never
        // fetch it (the KEF LSX does). Stop it first.
        if let Ok(
            ts @ (TransportState::Playing | TransportState::Paused | TransportState::Transitioning),
        ) = self.renderer.transport_state().await
        {
            debug!(transport = ?ts, "stopping renderer before a new track");
            if let Err(e) = self.renderer.stop().await {
                debug!(error = %e, "stop before new track failed");
            }
        }
        self.renderer.set_uri(&url, &didl).await?;
        if start_ms > SEEK_TOLERANCE_MS {
            // Renderers like the KEF LSX refuse Seek until audio is already
            // coming out, so the start of the track would be heard first.
            // Mute until the renderer plays from the start position.
            let muted = self.mute_for_start().await;
            let r = self.play_from(start_ms).await;
            if muted {
                self.unmute_after_start().await;
            }
            r?;
        } else {
            self.renderer.play().await?;
        }
        self.send(codec::file_audio_quality_changed(
            file.format_id,
            file.sampling_rate_hz,
            file.bit_depth,
        ))
        .await;
        Ok(())
    }

    /// Mute for a start seek. True when we muted (and must unmute).
    async fn mute_for_start(&self) -> bool {
        if self.renderer.muted().await.ok().flatten() == Some(true) {
            return false; // Muted by the listener: leave it alone.
        }
        match self.renderer.set_mute(true).await {
            Ok(()) => true,
            Err(e) => {
                debug!(error = %e, "cannot mute for start seek");
                false
            }
        }
    }

    async fn unmute_after_start(&self) {
        for attempt in 1..=3 {
            match self.renderer.set_mute(false).await {
                Ok(()) => return,
                Err(e) => warn!(attempt, error = %e, "unmute after start seek failed"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// Play, seek to `start_ms` as soon as the renderer accepts it, and wait
    /// until it plays from there (or give up after a few seconds).
    async fn play_from(&mut self, start_ms: u32) -> anyhow::Result<()> {
        self.renderer.play().await?;
        let deadline = Instant::now() + START_SEEK_WINDOW;
        let mut tries = 0u32;
        loop {
            if self.interrupted() {
                info!(start_ms, tries, "start seek abandoned for a newer command");
                return Ok(());
            }
            tries += 1;
            match self.renderer.seek(start_ms).await {
                Ok(()) => break,
                Err(e) if Instant::now() < deadline => {
                    debug!(tries, error = %e, "start seek refused");
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(e) => {
                    warn!(start_ms, tries, error = %e, "start seek failed");
                    return Ok(());
                }
            }
        }
        self.seeked_at = Some(Instant::now());
        self.renderer_pos = None;
        let seeked = Instant::now();
        let deadline = seeked + START_LAND_WINDOW;
        // Some renderers report the new position at once while still playing
        // buffered audio from before the seek; the LSX pauses to reopen the
        // stream first. Trust the position after that pause, or after a while.
        let mut reopened = false;
        while Instant::now() < deadline {
            if self.interrupted() {
                info!(start_ms, "start seek wait cut short by a newer command");
                return Ok(());
            }
            let ts = self.renderer.transport_state().await.ok();
            reopened |= ts.is_some_and(|ts| ts != TransportState::Playing);
            let pos = self.renderer.position().await.ok().flatten();
            let trusted = reopened || seeked.elapsed() > START_TRUST_AFTER;
            if trusted && ts.is_some_and(|ts| landed(ts, pos, start_ms)) {
                info!(
                    start_ms,
                    tries,
                    reopened,
                    wait_ms = seeked.elapsed().as_millis() as u64,
                    "start seek landed"
                );
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        warn!(start_ms, "start seek did not land in time");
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
        if settling_after_seek(self.state, ts, self.seeked_at.map(|t| t.elapsed())) {
            debug!(transport = ?ts, "renderer settling after seek");
            return;
        }
        match (self.state, ts) {
            (State::Playing, TransportState::Playing) => {
                self.seen_playing = true;
                let seeking = self.seeked_at.take().is_some();
                if let Ok(Some(p)) = self.renderer.position().await {
                    if !seeking && wrapped_to_start(self.renderer_pos, p, self.duration_ms) {
                        info!(
                            last_ms = self.renderer_pos,
                            duration_ms = self.duration_ms,
                            "renderer back at the start while playing"
                        );
                        self.track_ended().await;
                        return;
                    }
                    self.renderer_pos = (!seeking).then_some(p);
                    self.set_position(p);
                }
            }
            (State::Playing, TransportState::Paused) => {
                info!("renderer paused outside qobuz");
                let p = self.position_now();
                self.state = State::Paused;
                self.paused_stop_polls = 0;
                self.set_position(p);
                self.send_state().await;
            }
            (State::Playing, TransportState::Stopped | TransportState::NoMedia) => {
                if !self.seen_playing && self.loaded_at.elapsed() <= Duration::from_secs(15) {
                    // Still starting up: not stopped yet.
                } else if stopped_at_end(self.renderer_pos, self.duration_ms) {
                    self.track_ended().await;
                } else {
                    // Stopped halfway by another app (the Loxone audioserver
                    // pauses an LSX with Stop): hold the track as paused. The
                    // renderer lost it, so a play loads it again from here.
                    let p = self.renderer_pos.unwrap_or_else(|| self.position_now());
                    info!(
                        position_ms = p,
                        "renderer stopped outside qobuz, holding as paused"
                    );
                    self.state = State::Paused;
                    self.on_renderer = false;
                    self.renderer_pos = None;
                    self.set_position(p);
                    self.send_state().await;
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
            // Keep the last track: PLAY after the end of the queue (the app
            // sends no item then) starts it again from the beginning.
            self.state = State::Stopped;
            self.on_renderer = false;
            self.set_position(0);
            self.send_state().await;
        }
    }

    async fn send_state(&mut self) {
        self.publish();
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

    /// Never waits: the session task may itself be waiting to hand us an
    /// event, and waiting on each other would stall both. Everything sent is
    /// current state that the next report repeats, so a full queue drops it.
    async fn send(&self, m: pb::QConnectMessage) {
        if !self.active {
            return;
        }
        if let Err(mpsc::error::TrySendError::Full(m)) = self.out.try_send(m) {
            warn!(
                message_type = m.message_type.unwrap_or_default(),
                "qconnect send queue full, message dropped"
            );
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

    #[test]
    fn pause_right_after_seek_is_ignored() {
        let just = Some(Duration::from_secs(2));
        assert!(settling_after_seek(
            State::Playing,
            TransportState::Paused,
            just
        ));
        assert!(settling_after_seek(
            State::Playing,
            TransportState::Stopped,
            just
        ));
        assert!(settling_after_seek(
            State::Playing,
            TransportState::NoMedia,
            just
        ));
    }

    #[test]
    fn pause_long_after_seek_or_without_seek_counts() {
        let long = Some(SEEK_GRACE + Duration::from_secs(1));
        assert!(!settling_after_seek(
            State::Playing,
            TransportState::Paused,
            long
        ));
        assert!(!settling_after_seek(
            State::Playing,
            TransportState::Paused,
            None
        ));
    }

    #[test]
    fn settling_only_hides_playing_to_not_playing() {
        let just = Some(Duration::from_secs(1));
        assert!(!settling_after_seek(
            State::Playing,
            TransportState::Playing,
            just
        ));
        assert!(!settling_after_seek(
            State::Paused,
            TransportState::Stopped,
            just
        ));
    }

    #[test]
    fn switch_back_to_same_track_keeps_the_app_position() {
        // What the app sends when it selects this speaker again: the loaded
        // track, a position, PLAYING. The player starts it there.
        let d = decide(
            Some(A),
            0,
            &set_state(Some(playing::PLAYING), Some(104_328), Some(item(1, 100))),
        );
        assert_eq!(
            d,
            Decision::Control {
                seek_ms: Some(104_328),
                playing_state: Some(playing::PLAYING)
            }
        );
    }

    #[test]
    fn start_seek_lands_only_near_the_target() {
        // Still playing the start of the track: keep muted.
        assert!(!landed(TransportState::Playing, Some(1_500), 45_778));
        // Reopening the stream after the seek.
        assert!(!landed(TransportState::Paused, Some(45_800), 45_778));
        assert!(!landed(TransportState::Playing, None, 45_778));
        // Playing from the target (position may lag a little).
        assert!(landed(TransportState::Playing, Some(45_000), 45_778));
        assert!(landed(TransportState::Playing, Some(46_200), 45_778));
    }

    #[test]
    fn play_after_queue_end_restarts_the_kept_track() {
        // The app sends PLAYING with no item; the ended track is still kept.
        let d = decide(Some(A), 0, &set_state(Some(playing::PLAYING), None, None));
        assert_eq!(
            d,
            Decision::Control {
                seek_ms: None,
                playing_state: Some(playing::PLAYING)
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

    fn test_player() -> (
        Player,
        mpsc::Sender<SessionEvent>,
        mpsc::Receiver<pb::QConnectMessage>,
    ) {
        test_player_with_queue(2)
    }

    fn test_player_with_queue(
        out_cap: usize,
    ) -> (
        Player,
        mpsc::Sender<SessionEvent>,
        mpsc::Receiver<pb::QConnectMessage>,
    ) {
        let dir = std::env::temp_dir().join(format!("qc-player-test-{}", std::process::id()));
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (out_tx, out_rx) = mpsc::channel(out_cap);
        let (status_tx, _) = watch::channel(Status::new(27));
        let p = Player::new(
            Renderer::for_test("http://127.0.0.1:9/"),
            Arc::new(Qobuz::new(&dir).unwrap()),
            Relay::new("http://127.0.0.1:7120".into()).unwrap(),
            ev_rx,
            out_tx,
            27,
            status_tx,
        );
        (p, ev_tx, out_rx)
    }

    #[test]
    fn back_at_the_start_after_the_end_is_an_end() {
        // The LSX at the end of a 3:28 track: last seen at 3:25, now 0:00.
        assert!(wrapped_to_start(Some(205_000), 0, 208_000));
        assert!(wrapped_to_start(Some(194_000), 1_000, 208_000));
        // Still playing on, or the first poll of a track.
        assert!(!wrapped_to_start(Some(205_000), 206_000, 208_000));
        assert!(!wrapped_to_start(None, 0, 208_000));
        // Back at the start from the middle: not an end.
        assert!(!wrapped_to_start(Some(120_000), 0, 208_000));
        // Duration unknown, or a track shorter than the window.
        assert!(!wrapped_to_start(Some(205_000), 0, 0));
        assert!(!wrapped_to_start(Some(9_000), 0, 10_000));
    }

    #[test]
    fn a_stop_halfway_is_not_an_end() {
        // Last seen at 3:25 of 3:28: the track ran out.
        assert!(stopped_at_end(Some(205_000), 208_000));
        // Last seen at 1:00: stopped from outside (Loxone's pause).
        assert!(!stopped_at_end(Some(60_000), 208_000));
        // Nothing to go on: keep ending the track as before.
        assert!(stopped_at_end(None, 208_000));
        assert!(stopped_at_end(Some(60_000), 0));
    }

    #[test]
    fn only_commands_interrupt_a_wait() {
        assert!(interrupts(&SessionEvent::SetState(set_state(
            Some(playing::PAUSED),
            None,
            None
        ))));
        assert!(interrupts(&SessionEvent::SetState(set_state(
            None,
            Some(30_000),
            None
        ))));
        assert!(interrupts(&SessionEvent::SetState(set_state(
            None,
            None,
            Some(pb::QueueTrackRef {
                queue_item_id: Some(2),
                track_id: Some(200),
                context_uuid: None,
            })
        ))));
        // Queue only, as the app sends right after a play: not a command.
        let mut queue_only = set_state(None, None, None);
        queue_only.queue_version = Some(pb::QueueVersion {
            major: Some(34),
            minor: Some(2),
        });
        queue_only.next_queue_item = Some(pb::QueueTrackRef {
            queue_item_id: Some(1),
            track_id: Some(19487307),
            context_uuid: None,
        });
        assert!(!interrupts(&SessionEvent::SetState(queue_only)));
        assert!(interrupts(&SessionEvent::Active(false)));
        assert!(interrupts(&SessionEvent::Disconnected));
        assert!(!interrupts(&SessionEvent::SetVolume {
            volume: Some(10),
            delta: None
        }));
        assert!(!interrupts(&SessionEvent::SetMaxQuality(6)));
        assert!(!interrupts(&SessionEvent::Active(true)));
    }

    #[tokio::test]
    async fn interrupted_keeps_events_in_order() {
        let (mut p, tx, _out) = test_player();
        tx.send(SessionEvent::SetMaxQuality(6)).await.unwrap();
        assert!(!p.interrupted(), "quality change does not cut the wait");
        tx.send(SessionEvent::SetState(set_state(
            Some(playing::PAUSED),
            None,
            None,
        )))
        .await
        .unwrap();
        assert!(p.interrupted());
        // Still interrupted while the command waits to be handled.
        assert!(p.interrupted());
        assert!(matches!(p.pending[0], SessionEvent::SetMaxQuality(6)));
        assert!(matches!(p.pending[1], SessionEvent::SetState(_)));
        assert_eq!(p.pending.len(), 2);
    }

    #[tokio::test]
    async fn send_drops_instead_of_waiting_on_a_full_queue() {
        let (mut p, _tx, mut out) = test_player();
        p.active = true;
        for v in 0..5 {
            // Would hang here if `send` waited for room (queue holds 2).
            p.send(codec::volume_changed(v)).await;
        }
        let first = out.try_recv().unwrap();
        assert_eq!(first.rndr_srvr_volume_changed.unwrap().volume, Some(0));
        assert!(out.try_recv().is_ok());
        assert!(out.try_recv().is_err());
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

    /// The message types sent so far.
    fn sent(out: &mut mpsc::Receiver<pb::QConnectMessage>) -> Vec<i32> {
        std::iter::from_fn(|| out.try_recv().ok())
            .filter_map(|m| m.message_type)
            .collect()
    }

    fn skipping_player() -> (Player, mpsc::Receiver<pb::QConnectMessage>) {
        let (mut p, _tx, out) = test_player_with_queue(16);
        p.active = true;
        p.current = Some(A);
        (p, out)
    }

    #[tokio::test]
    async fn unavailable_track_reports_loading_and_asks_for_next() {
        let (mut p, mut out) = skipping_player();
        p.skip_unavailable(A).await;
        assert_eq!(p.state, State::Loading);
        assert_eq!(p.skipping.map(|(i, _)| i), Some(A));
        assert_eq!(
            sent(&mut out),
            vec![
                codec::msg::RNDR_SRVR_STATE_UPDATED,
                codec::msg::RNDR_SRVR_RENDERER_ACTION
            ]
        );
    }

    #[tokio::test]
    async fn pause_wins_over_a_pending_skip() {
        let (mut p, _out) = skipping_player();
        p.skip_unavailable(A).await;
        // The app replays the failed item with PLAYING: keep waiting.
        p.set_state(set_state(
            Some(playing::PLAYING),
            Some(0),
            Some(item(1, 100)),
        ))
        .await;
        assert_eq!(p.state, State::Loading);
        assert!(p.skipping.is_some());
        p.set_state(set_state(Some(playing::PAUSED), None, Some(item(1, 100))))
            .await;
        assert_eq!(p.state, State::Paused);
        assert!(p.skipping.is_none());
    }

    #[tokio::test]
    async fn too_many_unavailable_tracks_stop() {
        let (mut p, mut out) = skipping_player();
        p.skips = MAX_SKIPS;
        p.skip_unavailable(A).await;
        assert_eq!(p.state, State::Stopped);
        assert!(p.skipping.is_none());
        assert_eq!(sent(&mut out), vec![codec::msg::RNDR_SRVR_STATE_UPDATED]);
    }

    #[tokio::test]
    async fn no_next_track_in_time_stops() {
        let (mut p, _out) = skipping_player();
        p.skip_unavailable(A).await;
        p.check_skip_timeout().await;
        assert_eq!(p.state, State::Loading, "still within the wait");
        let long_ago = Instant::now()
            .checked_sub(SKIP_WAIT + Duration::from_secs(1))
            .unwrap();
        p.skipping = Some((A, long_ago));
        p.check_skip_timeout().await;
        assert_eq!(p.state, State::Stopped);
        assert!(p.skipping.is_none());
    }

    #[tokio::test]
    async fn no_volume_reported_without_rendering_control() {
        let (mut p, _tx, mut out) = test_player_with_queue(16);
        p.renderer.rendering_control = None;
        p.handle(SessionEvent::Active(true)).await;
        p.handle(SessionEvent::SetVolume {
            volume: Some(30),
            delta: None,
        })
        .await;
        assert_eq!(sent(&mut out), vec![codec::msg::RNDR_SRVR_STATE_UPDATED]);
    }
}
