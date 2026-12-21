//! Data types shared by the control surface: the pipeline's `PlayoutController` produces them,
//! the HTTP handlers in `playout-server` serialise them (contract C3/C4, M3).
//!
//! Pure data, no behaviour: keeps `playout-core` free of I/O and lets the server and pipeline
//! agree on the vocabulary without depending on each other's internals.

use crate::edit::EditRejection;
use crate::scheduler::{PlannedSlot, SlotRef};
use crate::scte35::CueDecision;
use serde::Serialize;

/// What an applied edit/take/cut did on air.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectKind {
    /// An item was put on air by a take.
    Took,
    /// The on-air item was cut.
    Cut,
    /// Nothing changed on air.
    None,
}

/// One on-air effect of an applied request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditEffect {
    /// Kind of effect.
    pub kind: EffectKind,
    /// Item concerned (the one going on air for `took`/`cut`).
    pub item_id: Option<String>,
    /// Timeline time at which the effect is expected on air, ns.
    pub expected_at_ns: Option<i64>,
}

/// Success result of an edit, take or cut (body of the HTTP 200/202 response).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EditApplied {
    /// New playlist revision (unchanged for take/cut without edit).
    pub revision: u64,
    /// Items starting before this timeline time (ns) are frozen.
    pub frozen_until_ns: i64,
    /// On-air effects.
    pub effects: Vec<EditEffect>,
    /// Convenience copy of `effects[0].expected_at_ns` (take/cut/take-edit), `None` if nothing changes on air.
    pub expected_at_ns: Option<i64>,
    /// Items whose pre-flight result was unknown (network/token/5xx); applied anyway.
    pub unverified_items: Vec<String>,
}

/// Why a control request failed. `Rejected` covers scheduler-level rejections; the others come
/// from pre-flight and the engine. Each maps to a stable HTTP `code` (see `docs/ARCHITECTURE.md` C4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlError {
    /// Rejected by the pure edit rules (`revision_conflict`, `frozen_horizon`, `unknown_item`, `invalid_playlist`).
    Rejected(EditRejection),
    /// Pre-flight: the flow or its media is gone (TAMS 404/empty) (`item_gone`).
    ItemGone {
        /// Item id.
        item_id: String,
    },
    /// Pre-flight: the flow format does not match the program (`format_mismatch`).
    FormatMismatch {
        /// Item id.
        item_id: String,
        /// What differs.
        detail: String,
    },
    /// The item uses an unsupported feature, e.g. `audio_flows` (`unsupported`).
    Unsupported {
        /// Item id.
        item_id: String,
        /// Feature name.
        feature: String,
    },
    /// The scheduler/engine is not running (shutting down or not started) (`not_ready`).
    Unavailable(String),
}

impl From<EditRejection> for ControlError {
    fn from(r: EditRejection) -> Self {
        ControlError::Rejected(r)
    }
}

/// One entry of the status event ring buffer (`GET /events`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StatusEvent {
    /// Monotonic id, starting at 1.
    pub id: u64,
    /// Timeline time the event refers to, ns.
    pub at_ns: i64,
    /// Stable event name, e.g. `item_started`, `cut_to`, `live_starved`, `cue_sent`, `cue_missed`, `edit_applied`,
    /// `loudness_fault` ([`StatusEvent::LOUDNESS_FAULT`]).
    pub kind: String,
    /// Item concerned, if any.
    pub item_id: Option<String>,
    /// Free-form details (never secrets or presigned URLs).
    pub detail: serde_json::Value,
}

impl StatusEvent {
    /// Event kind: the loudness controller or limiter faulted and the channel fell back to
    /// pass-through (ADR 0002 §5). The program pipeline is not restarted.
    pub const LOUDNESS_FAULT: &'static str = "loudness_fault";
}

/// Snapshot for `GET /status`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ControlView {
    /// Current playlist revision.
    pub revision: u64,
    /// Slot on air, if any.
    pub on_air: Option<PlannedSlot>,
    /// Upcoming slots (bounded).
    pub next: Vec<PlannedSlot>,
    /// Items starting before this timeline time (ns) are frozen.
    pub frozen_until_ns: i64,
    /// Current timeline time (program running time), ns.
    pub now_ns: i64,
    /// Unix time in ns corresponding to timeline 0 (anchors `start_time` items).
    pub timeline_origin_unix_ns: i64,
    /// Live head lag of the on-air live item, ns (`None` if not live).
    pub live_head_lag_ns: Option<i64>,
    /// Cues derived but not yet sent.
    pub pending_cues: Vec<CueDecision>,
    /// Slot of an in-progress take that is still waiting for its first frame.
    pub taking: Option<SlotRef>,
}
