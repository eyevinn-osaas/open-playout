//! Playlist model, validation, scheduling and SCTE-35 model. No GStreamer, network or
//! async-runtime dependencies: everything here is pure and deterministically testable.
//!
//! Modules:
//! * [`timerange`]: exact-ns TAMS timerange parsing (small copy; `tams-client` has the full one).
//! * [`scheduler`]: the sequential playback state machine (clock and events in, decisions out),
//!   including the frozen-horizon calculation (ADR 0001 §12).
//! * [`scte35`]: cue helpers and absolute cue positioning (ADR 0001 §13, modelled only in M2).
//! * [`edit`]: live playlist edits (operations, rejection reasons, pure `apply`).
//! * [`grid`]: exact frame-grid arithmetic.
//! * [`loudness`]: loudness settings, validation and the pure gain controller (ADR 0002).
//! * [`control`]: data types shared by the control surface (pipeline driver and HTTP server).

pub mod control;
pub mod edit;
pub mod grid;
pub mod loudness;
pub mod rfc3339;
pub mod scheduler;
pub mod scte35;
pub mod timerange;
mod validate;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Errors from loading or validating a [`Playlist`]. Item-level errors carry the item id
/// (or index when the id itself is the problem) so callers can report precisely.
#[derive(Debug, thiserror::Error)]
pub enum PlaylistError {
    /// The JSON could not be parsed into the playlist model.
    #[error("invalid playlist json: {0}")]
    Json(#[from] serde_json::Error),
    /// The playlist has no items.
    #[error("playlist has no items")]
    Empty,
    /// Item at this index has a timerange whose end is not after its start.
    #[error("item {0}: timerange end must be after start")]
    BadTimerange(usize),
    /// Item id is empty or whitespace.
    #[error("item {index}: id must not be empty")]
    EmptyItemId {
        /// Position of the item in the playlist.
        index: usize,
    },
    /// Two items share an id.
    #[error("duplicate item id {id:?} (items {first} and {second})")]
    DuplicateItemId {
        /// The repeated id.
        id: String,
        /// Index of first occurrence.
        first: usize,
        /// Index of second occurrence.
        second: usize,
    },
    /// The timerange string is not a valid TAMS timerange.
    #[error("item {item:?}: invalid timerange: {source}")]
    InvalidTimerange {
        /// Item id.
        item: String,
        /// Parse failure.
        #[source]
        source: timerange::TimeRangeError,
    },
    /// The timerange has no start or no end (live/open-ended items are not supported before M3).
    #[error("item {item:?}: timerange must have both start and end")]
    UnboundedTimerange {
        /// Item id.
        item: String,
    },
    /// The TAMS store URL is not a plain http(s) URL.
    #[error("item {item:?}: invalid store url: {reason}")]
    InvalidStore {
        /// Item id.
        item: String,
        /// What is wrong.
        reason: String,
    },
    /// A flow id is the nil UUID.
    #[error("item {item:?}: {field} must not be the nil uuid")]
    NilFlowId {
        /// Item id.
        item: String,
        /// `flow_id`, `audio_flows[i]` or `subtitle_flows[k].flow_id`.
        field: String,
    },
    /// The same flow id appears twice in one item (video and audio, or audio repeated).
    #[error("item {item:?}: flow {flow} listed more than once")]
    DuplicateFlow {
        /// Item id.
        item: String,
        /// The repeated flow id.
        flow: Uuid,
    },
    /// A live item (open-ended timerange or `live_edge`) has no positive `duration_ms`.
    #[error("item {item:?}: live items require duration_ms > 0")]
    LiveNeedsDuration {
        /// Item id.
        item: String,
    },
    /// `start_time` is invalid or not allowed here.
    #[error("item {item:?}: start_time: {reason}")]
    InvalidStartTime {
        /// Item id.
        item: String,
        /// What is wrong.
        reason: String,
    },
    /// A SCTE-35 cue failed its sanity check.
    #[error("item {item:?}: scte35 cue {cue_index}: {reason}")]
    InvalidCue {
        /// Item id.
        item: String,
        /// Index in the item's cue list.
        cue_index: usize,
        /// What is wrong.
        reason: String,
    },
    /// A subtitle flow entry is invalid (bad `lang` or a repeated `lang`).
    #[error("item {item:?}: subtitle_flows[{index}]: {reason}")]
    InvalidSubtitleFlow {
        /// Item id.
        item: String,
        /// Index in the item's `subtitle_flows` list.
        index: usize,
        /// What is wrong.
        reason: String,
    },
}

/// A DVB-TTML subtitle flow (ETSI EN 303 560) for one language, see issue #37.
///
/// Both fields are required. Subtitles are best effort: a missing or broken subtitle flow
/// never affects video or audio.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SubtitleFlow {
    /// TAMS flow id of the TTML data flow.
    pub flow_id: Uuid,
    /// ISO 639-2 code, 3 lowercase ASCII letters (TTML_subtitling_descriptor
    /// ISO_639_language_code).
    pub lang: String,
}

/// Reference to media in a TAMS store (Time-addressable Media Store).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct TamsRef {
    /// Base URL of the TAMS service, e.g. <https://tams.example.com>
    pub store: String,
    /// Flow id (video flow). Audio flows are resolved via the flow's source collection
    /// or listed explicitly in `audio_flows`.
    pub flow_id: Uuid,
    #[serde(default)]
    pub audio_flows: Vec<Uuid>,
    /// DVB-TTML subtitle flows, one per language (issue #37). Accepted and validated; not
    /// emitted in the output yet. Omitted from serialisation when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitle_flows: Vec<SubtitleFlow>,
    /// TAMS timerange string, e.g. "[0:0_10:0)". Validated in playout-core via
    /// [`timerange`]; fully resolved against the store in tams-client.
    ///
    /// For a live (growing) flow the end may be open, e.g. `"[1700000000:0_"`; see
    /// [`is_live`](Self::is_live).
    pub timerange: String,
    /// Follow the live edge of the flow: the item starts at `head - live_delay` instead of at
    /// the timerange start (M3). Requires [`PlaylistItem::duration_ms`].
    #[serde(default)]
    pub live_edge: bool,
}

impl TamsRef {
    /// Whether this reference points at a growing flow: `live_edge` is set or the timerange has
    /// an open end. Unparseable timeranges are not live (validation reports them).
    pub fn is_live(&self) -> bool {
        self.live_edge
            || timerange::TimeRange::parse(&self.timerange)
                .map(|r| r.end_ns.is_none())
                .unwrap_or(false)
    }

    /// Parse `timerange` into exact half-open `[start, end)` TAI nanoseconds.
    /// Requires both bounds; does not check `end > start` (see [`Playlist::validate`]).
    pub fn range_ns(&self) -> Result<(i64, i64), timerange::TimeRangeError> {
        timerange::TimeRange::parse(&self.timerange)?.half_open_ns()
    }
}

/// Where an offset is measured from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CueAnchor {
    ItemStart,
    ItemEnd,
}

/// SCTE-35 cue generated from the playlist (ADR 0001 §13).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Scte35Cue {
    /// splice_insert: out-of-network (ad break start) with optional duration/auto-return.
    SpliceOut {
        event_id: u32,
        anchor: CueAnchor,
        /// Offset in milliseconds from the anchor (may be negative).
        offset_ms: i64,
        duration_ms: Option<u64>,
        #[serde(default)]
        auto_return: bool,
    },
    /// splice_insert: return to network.
    SpliceIn {
        event_id: u32,
        anchor: CueAnchor,
        offset_ms: i64,
    },
    /// time_signal with a segmentation descriptor.
    TimeSignal {
        event_id: u32,
        anchor: CueAnchor,
        offset_ms: i64,
        segmentation_type_id: u8,
        #[serde(default)]
        upid: Option<String>,
        duration_ms: Option<u64>,
    },
}

/// What to do when a hard-timed item (`start_time`) is reached while the previous item still plays,
/// or ends before the hard time (ADR 0001 §12).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OverrunPolicy {
    /// Cut the previous item at the hard time (default).
    #[default]
    Cut,
    /// Let the previous item finish; the hard-timed item starts late (`HardTimeMissed`).
    Extend,
    /// Keep the previous item and skip the hard-timed item.
    SkipNext,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PlaylistItem {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Hard start time (RFC 3339). If absent the item follows the previous one (ADR §11).
    #[serde(default)]
    pub start_time: Option<String>,
    pub tams: TamsRef,
    #[serde(default)]
    pub scte35: Vec<Scte35Cue>,
    /// Time budget of the item in ms. Required for live items (open-ended timerange or
    /// `live_edge`); the item ends earlier on cut/take/hard time. Ignored for bounded items.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Per-item override of the global hard-time overrun policy. Only valid with `start_time`.
    #[serde(default)]
    pub on_overrun: Option<OverrunPolicy>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Playlist {
    pub id: String,
    /// Monotonic revision, bumped on every change; used for If-Match concurrency (ADR §11).
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub name: Option<String>,
    /// Restart from the first item after the last one.
    #[serde(default, rename = "loop")]
    pub loop_playlist: bool,
    pub items: Vec<PlaylistItem>,
}

impl Playlist {
    /// Parse JSON and [`validate`](Self::validate).
    pub fn from_json(s: &str) -> Result<Self, PlaylistError> {
        let p: Playlist = serde_json::from_str(s)?;
        p.validate()?;
        Ok(p)
    }

    /// Like [`from_json`](Self::from_json) but an empty `items` list is accepted (idle output).
    pub fn from_json_allow_empty(s: &str) -> Result<Self, PlaylistError> {
        let p: Playlist = serde_json::from_str(s)?;
        p.validate_allow_empty()?;
        Ok(p)
    }

    /// Validate structure: non-empty, unique non-empty item ids, valid bounded timeranges
    /// with `end > start`, non-nil unique flow ids, http(s) store URLs without embedded
    /// credentials, and sane SCTE-35 cues. Reports the first problem found, in item order.
    /// Does not contact any store.
    pub fn validate(&self) -> Result<(), PlaylistError> {
        validate::validate_playlist(self)
    }

    /// Like [`validate`](Self::validate) but an empty playlist is accepted (idle output).
    pub fn validate_allow_empty(&self) -> Result<(), PlaylistError> {
        if self.items.is_empty() {
            return Ok(());
        }
        validate::validate_playlist(self)
    }

    /// Nominal duration of each item in ns (`end - start` of its timerange).
    /// Fails like [`validate`](Self::validate) on a bad timerange.
    pub fn item_durations_ns(&self) -> Result<Vec<i64>, PlaylistError> {
        self.items
            .iter()
            .enumerate()
            .map(|(i, it)| validate::item_duration_ns(i, it))
            .collect()
    }
}

/// One media object (a TS segment) of a flow, as resolved from a TAMS store.
/// Shared contract between `tams-client` (produces) and `playout-pipeline` (consumes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaSegment {
    pub object_id: String,
    /// Presigned GET URLs, tried in order. Never contain credentials we own; may expire.
    pub urls: Vec<String>,
    /// Start of this segment on the flow timeline (TAI nanoseconds).
    pub start_ns: i64,
    /// End (exclusive) on the flow timeline (TAI nanoseconds).
    pub end_ns: i64,
    /// Offset to add to the object's own timestamps to get flow time (TAMS `ts_offset`), ns.
    pub ts_offset_ns: i64,
    /// Portion of the object actually used, in object time (TAMS `object_timerange`), if partial.
    pub object_range_ns: Option<(i64, i64)>,
}

/// Request for a sliding window of segments of one item (M3, ADR 0001 §14 "Live edge").
/// Produced by the scheduler, executed by the resolver (`ClipResolver::resolve_window`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowRequest {
    /// Item to resolve.
    pub item_id: String,
    /// Window start on the flow timeline (TAI ns, inclusive).
    pub from_ns: i64,
    /// Window end on the flow timeline (TAI ns, exclusive).
    pub to_ns: i64,
    /// Live only: only segments ending after this time are interesting; the resolver long-polls
    /// (`newer_than`) until one exists or `wait_ms` elapses. `None` = plain listing.
    pub after_ns: Option<i64>,
    /// Maximum long-poll hold in ms (0 = do not wait).
    pub wait_ms: u64,
}

/// Result of resolving one [`WindowRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedWindow {
    /// Format of the flow (checked against the program).
    pub format: FlowFormat,
    /// Segments in presentation order overlapping the window. Gaps in the chain are reported by
    /// the segment timestamps, not hidden.
    pub segments: Vec<MediaSegment>,
    /// The listing is complete up to this flow time (TAI ns).
    pub covered_to_ns: i64,
    /// Live: end of the newest segment of the flow (`None` for bounded flows or empty live flows).
    pub head_ns: Option<i64>,
    /// The flow's timerange is closed: no more segments will appear after `covered_to_ns`.
    pub ended: bool,
}

/// Result of a pre-flight check of an item against its store and the program format
/// (`tams-client::TamsClient::preflight`, `ClipResolver::preflight`; ADR 0001 §14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Preflight {
    /// The flow covers the item's timerange (live: the flow has a head).
    pub covers_timerange: bool,
    /// The flow format matches the program format.
    pub format_ok: bool,
    /// Number of segments found for the timerange (0 for an empty live flow).
    pub segments_found: usize,
}

/// Properties of the flow needed to check the program format (ADR §11).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FlowFormat {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<(u32, u32)>,
    pub video_codec: Option<String>,
    pub container: Option<String>,
    pub audio_channels: Option<u32>,
    pub audio_sample_rate: Option<u32>,
}

/// A playlist item resolved to concrete media: ordered segments plus exact trim,
/// ready to be played. Produced by `tams-client`, consumed by `playout-pipeline`.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedClip {
    pub item_id: String,
    pub format: FlowFormat,
    /// Segments in presentation order covering at least [in_ns, out_ns).
    pub segments: Vec<MediaSegment>,
    /// Exact in/out on the flow timeline (TAI ns) requested by the playlist item.
    pub in_ns: i64,
    pub out_ns: i64,
}

impl ResolvedClip {
    pub fn duration_ns(&self) -> i64 {
        self.out_ns - self.in_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example() {
        let s = include_str!("../../../examples/playlist.json");
        let p = Playlist::from_json(s).unwrap();
        assert_eq!(p.items.len(), 2);
        assert_eq!(p.revision, 1);
        assert_eq!(p.items[0].scte35.len(), 2);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    fn r(tr: &str, live_edge: bool) -> TamsRef {
        TamsRef {
            timerange: tr.into(),
            live_edge,
            ..Default::default()
        }
    }

    #[test]
    fn is_live_detects_open_end_and_live_edge() {
        assert!(!r("[0:0_10:0)", false).is_live());
        assert!(r("[5:0_", false).is_live());
        assert!(r("[5:0_)", false).is_live());
        assert!(r("[0:0_10:0)", true).is_live());
        assert!(!r("garbage", false).is_live());
    }

    #[test]
    fn new_fields_default_when_absent() {
        let it: PlaylistItem = serde_json::from_str(
            r#"{"id":"a","tams":{"store":"http://x","flow_id":"00000000-0000-0000-0000-000000000001","timerange":"[0:0_1:0)"}}"#,
        )
        .unwrap();
        assert!(!it.tams.live_edge);
        assert_eq!(it.duration_ms, None);
        assert_eq!(it.on_overrun, None);
        let it: PlaylistItem = serde_json::from_str(
            r#"{"id":"a","duration_ms":5000,"on_overrun":"skip_next","tams":{"store":"http://x","flow_id":"00000000-0000-0000-0000-000000000001","timerange":"[0:0_","live_edge":true}}"#,
        )
        .unwrap();
        assert_eq!(it.on_overrun, Some(OverrunPolicy::SkipNext));
        assert!(it.tams.is_live());
    }
}
