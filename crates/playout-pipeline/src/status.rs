//! Broadcast status exposed to the control API (current item, position, fill counters).

use gstreamer as gst;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Maximum number of retained [`StatusEvent`]s (oldest are dropped).
pub const MAX_EVENTS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    /// Output pipeline is connecting / first clip is preparing.
    Starting,
    /// A clip is on air.
    Playing,
    /// No clip on air; black + silence is being sent.
    Filling,
    /// Source exhausted and EOS sent downstream.
    Finished,
    /// Engine stopped.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputState {
    Connecting,
    Up,
    /// Output failed; supervisor is reconnecting.
    Reconnecting,
    Down,
}

#[derive(Debug, Clone)]
pub struct CurrentItem {
    /// Label of the clip: the URI for file clips, `item:<id>` for playlist items.
    pub uri: String,
    /// Playlist item id (playlist/segment clips).
    pub item_id: Option<String>,
    /// 0-based index of the item in the playlist (loop iterations restart at 0).
    pub playlist_index: Option<usize>,
    /// 0-based index of the clip in play order (loop iterations count separately).
    pub sequence: u64,
    /// Position within the clip (video frames emitted from the clip).
    pub position: gst::ClockTime,
    pub duration: Option<gst::ClockTime>,
}

impl CurrentItem {
    /// Fraction of the item played, 0.0..=1.0, when its duration is known.
    pub fn progress(&self) -> Option<f64> {
        let d = self.duration?.nseconds();
        if d == 0 {
            return None;
        }
        Some((self.position.nseconds() as f64 / d as f64).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    ClipStarted,
    /// The clip could not be played at all; black/silence is on air instead.
    ClipFailed,
    /// A playlist item could not be resolved and was skipped (fallback fill on air).
    ItemSkipped,
    /// A segment could not be fetched or decoded; its span was filled.
    SegmentFailed,
    /// Loudness normalization faulted and fell back to pass-through (ADR 0002 §5).
    LoudnessFault,
}

/// Notable occurrence, kept in a bounded ring for the control API.
#[derive(Debug, Clone)]
pub struct StatusEvent {
    /// Program running time when the event was recorded.
    pub at: gst::ClockTime,
    pub kind: EventKind,
    pub item_id: Option<String>,
    /// Human readable; never contains URL query strings or credentials.
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PlayoutStatus {
    pub state: PlayState,
    pub output: OutputState,
    pub current: Option<CurrentItem>,
    /// Program running time of the next video frame slot.
    pub program_position: gst::ClockTime,
    pub clips_started: u64,
    pub clips_completed: u64,
    pub clips_failed: u64,
    pub fill_video_frames: u64,
    pub fill_audio_chunks: u64,
    /// Number of distinct underflow episodes (data expected but queue empty).
    pub underflows: u64,
    pub output_restarts: u64,
    /// Playlist items skipped because they could not be resolved.
    pub items_skipped: u64,
    /// Segments that could not be fetched/decoded (their span was filled).
    pub segments_failed: u64,
    /// Segment fetch retries (a further round over the URL list after a failure).
    pub segment_retries: u64,
    /// Segment fetches that moved on to the next URL after a failure.
    pub url_failovers: u64,
    /// Video frames dropped at the program input because the encoder was behind real time
    /// (oldest dropped once the input queue holds `program::INPUT_MAX_TIME`).
    pub input_dropped_video_frames: u64,
    /// Audio chunks dropped at the program input for the same reason.
    pub input_dropped_audio_chunks: u64,
    /// Video queued at the program input (encoder backlog), sampled every engine tick.
    pub input_backlog: gst::ClockTime,
    pub last_error: Option<String>,
    /// Most recent events, oldest first (at most [`MAX_EVENTS`]).
    pub events: VecDeque<StatusEvent>,
}

impl Default for PlayoutStatus {
    fn default() -> Self {
        Self {
            state: PlayState::Starting,
            output: OutputState::Connecting,
            current: None,
            program_position: gst::ClockTime::ZERO,
            clips_started: 0,
            clips_completed: 0,
            clips_failed: 0,
            fill_video_frames: 0,
            fill_audio_chunks: 0,
            underflows: 0,
            output_restarts: 0,
            items_skipped: 0,
            segments_failed: 0,
            segment_retries: 0,
            url_failovers: 0,
            input_dropped_video_frames: 0,
            input_dropped_audio_chunks: 0,
            input_backlog: gst::ClockTime::ZERO,
            last_error: None,
            events: VecDeque::new(),
        }
    }
}

#[derive(Clone, Default)]
pub struct StatusHandle(Arc<Mutex<PlayoutStatus>>);

impl StatusHandle {
    pub fn snapshot(&self) -> PlayoutStatus {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn update(&self, f: impl FnOnce(&mut PlayoutStatus)) {
        f(&mut self.0.lock().unwrap());
    }

    pub(crate) fn push_event(&self, kind: EventKind, item_id: Option<String>, message: String) {
        self.update(|s| {
            if s.events.len() >= MAX_EVENTS {
                s.events.pop_front();
            }
            let at = s.program_position;
            s.events.push_back(StatusEvent {
                at,
                kind,
                item_id,
                message,
            });
        });
    }
}
