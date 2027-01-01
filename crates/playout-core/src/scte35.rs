//! SCTE-35 model, cue derivation and section encoder (ADR 0001 §13).
//!
//! * Accessors and sanity limits on [`Scte35Cue`] ([`Scte35Cue::check`]).
//! * [`absolute_cues`]: an item's relative cues on the playout timeline.
//! * [`derive_cues`]: frame-aligned [`CueDecision`]s with their send time (`at - preroll`), or a
//!   [`MissedCue`] when too little pre-roll remains.
//! * [`encode_section`] / [`encode_cancel`]: pure `splice_info_section` bytes incl. CRC32/MPEG-2.
//!   No I/O; `playout-pipeline` maps timeline ns to output PTS and injects the bytes.
//!
//! Encoding choices (ADR 0001 §13, decision D7/Q7b): `pts_adjustment` is passed in by the caller
//! (0 in M3); `splice_time` is always specified (no `splice_immediate`); `splice_insert` is
//! program-level with `event_id_compliance_flag = 1`; `time_signal` carries one
//! `segmentation_descriptor` (identifier `CUEI`), delivery not restricted, program segmentation,
//! UPID as type `0x0F` (URI) when given; no encryption, tier `0xFFF`, `sap_type` 3.

use crate::grid::{ns_to_90k, quantize_to_frame_ns, FrameRate};
use crate::{CueAnchor, PlaylistItem, Scte35Cue};
use serde::Serialize;

/// Longest UPID accepted (bytes), so a descriptor always fits `descriptor_length` (255).
pub const MAX_UPID_BYTES: usize = 200;

/// Largest accepted absolute cue offset from its anchor: 24 hours.
pub const MAX_CUE_OFFSET_MS: i64 = 24 * 3600 * 1000;
/// How far outside the item `[start, end]` a cue may land: 1 hour.
pub const MAX_CUE_OUTSIDE_ITEM_MS: i64 = 3600 * 1000;
/// Longest splice/segmentation duration representable in SCTE-35 (33 bits of 90 kHz ticks), in ms.
pub const MAX_SPLICE_DURATION_MS: u64 = (1u64 << 33) / 90;

impl Scte35Cue {
    /// The SCTE-35 `splice_event_id` / segmentation event id.
    pub fn event_id(&self) -> u32 {
        match self {
            Scte35Cue::SpliceOut { event_id, .. }
            | Scte35Cue::SpliceIn { event_id, .. }
            | Scte35Cue::TimeSignal { event_id, .. } => *event_id,
        }
    }

    /// The anchor the offset is measured from.
    pub fn anchor(&self) -> CueAnchor {
        match self {
            Scte35Cue::SpliceOut { anchor, .. }
            | Scte35Cue::SpliceIn { anchor, .. }
            | Scte35Cue::TimeSignal { anchor, .. } => *anchor,
        }
    }

    /// Offset in ms from the anchor (negative = before the anchor).
    pub fn offset_ms(&self) -> i64 {
        match self {
            Scte35Cue::SpliceOut { offset_ms, .. }
            | Scte35Cue::SpliceIn { offset_ms, .. }
            | Scte35Cue::TimeSignal { offset_ms, .. } => *offset_ms,
        }
    }

    /// Declared duration in ms, if any.
    pub fn duration_ms(&self) -> Option<u64> {
        match self {
            Scte35Cue::SpliceOut { duration_ms, .. }
            | Scte35Cue::TimeSignal { duration_ms, .. } => *duration_ms,
            Scte35Cue::SpliceIn { .. } => None,
        }
    }

    /// Cue position in ns relative to the item start, given the item duration.
    pub fn offset_from_item_start_ns(&self, item_duration_ns: i64) -> i64 {
        let base = match self.anchor() {
            CueAnchor::ItemStart => 0,
            CueAnchor::ItemEnd => item_duration_ns,
        };
        base.saturating_add(self.offset_ms().saturating_mul(1_000_000))
    }

    /// Check sanity limits. `item_duration_ns` is the item's nominal duration.
    /// Returns a human-readable reason on failure.
    pub fn check(&self, item_duration_ns: i64) -> Result<(), String> {
        let off = self.offset_ms();
        if off.unsigned_abs() > MAX_CUE_OFFSET_MS as u64 {
            return Err(format!("offset_ms {off} exceeds +/-{MAX_CUE_OFFSET_MS} ms"));
        }
        if let Some(d) = self.duration_ms() {
            if d == 0 {
                return Err("duration_ms must be greater than 0".into());
            }
            if d > MAX_SPLICE_DURATION_MS {
                return Err(format!(
                    "duration_ms {d} exceeds SCTE-35 maximum {MAX_SPLICE_DURATION_MS}"
                ));
            }
        }
        match self {
            Scte35Cue::SpliceOut {
                auto_return: true,
                duration_ms: None,
                ..
            } => return Err("auto_return requires duration_ms".into()),
            Scte35Cue::TimeSignal { upid: Some(u), .. } if u.trim().is_empty() => {
                return Err("upid must not be empty".into())
            }
            Scte35Cue::TimeSignal { upid: Some(u), .. } if u.len() > MAX_UPID_BYTES => {
                return Err(format!("upid exceeds {MAX_UPID_BYTES} bytes"))
            }
            _ => {}
        }
        let pos = self.offset_from_item_start_ns(item_duration_ns);
        let slack = MAX_CUE_OUTSIDE_ITEM_MS * 1_000_000;
        if pos < -slack || pos > item_duration_ns.saturating_add(slack) {
            return Err(format!(
                "cue lands {} ms from item start, outside the item (+/-{} ms slack)",
                pos / 1_000_000,
                MAX_CUE_OUTSIDE_ITEM_MS
            ));
        }
        Ok(())
    }
}

/// A cue positioned on the absolute playout timeline.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AbsoluteCue {
    /// Owning playlist item.
    pub item_id: String,
    /// Position in the cue list of the item (for stable ordering of equal times).
    pub cue_index: usize,
    /// Absolute time on the scheduler timeline, ns.
    pub at_ns: i64,
    /// The cue definition.
    pub cue: Scte35Cue,
}

/// Turn an item's relative cues into absolute events, sorted by `(at_ns, cue_index)`.
/// `item_start_ns`/`item_end_ns` are the item's planned start and end on the timeline.
pub fn absolute_cues(
    item: &PlaylistItem,
    item_start_ns: i64,
    item_end_ns: i64,
) -> Vec<AbsoluteCue> {
    let mut v: Vec<AbsoluteCue> = item
        .scte35
        .iter()
        .enumerate()
        .map(|(cue_index, cue)| {
            let base = match cue.anchor() {
                CueAnchor::ItemStart => item_start_ns,
                CueAnchor::ItemEnd => item_end_ns,
            };
            AbsoluteCue {
                item_id: item.id.clone(),
                cue_index,
                at_ns: base.saturating_add(cue.offset_ms().saturating_mul(1_000_000)),
                cue: cue.clone(),
            }
        })
        .collect();
    v.sort_by_key(|c| (c.at_ns, c.cue_index));
    v
}

/// Which SCTE-35 command a cue becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpliceKind {
    /// `splice_insert` with `out_of_network_indicator = 1`.
    Out,
    /// `splice_insert` with `out_of_network_indicator = 0`.
    In,
    /// `time_signal` + `segmentation_descriptor`.
    TimeSignal,
}

/// A cue ready to be sent: frame-aligned splice point and the time by which the section must be
/// injected. Output of the scheduler (`Decision::Cue`); input of [`encode_section`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CueDecision {
    /// `splice_event_id` / `segmentation_event_id`.
    pub event_id: u32,
    /// Owning playlist item.
    pub item_id: String,
    /// Index in the item's cue list.
    pub cue_index: usize,
    /// Command kind.
    pub kind: SpliceKind,
    /// Splice point on the timeline, ns, frame aligned.
    pub at_ns: i64,
    /// Inject the section at this timeline time, never earlier: `at_ns - preroll`, or "now" for a late cue.
    pub send_by_ns: i64,
    /// `break_duration` (out) or `segmentation_duration` (time signal), ns.
    pub duration_ns: Option<i64>,
    /// `break_duration.auto_return` (out only).
    pub auto_return: bool,
    /// `segmentation_type_id` (time signal only).
    pub segmentation_type_id: Option<u8>,
    /// UPID as URI string (type `0x0F`), time signal only.
    pub upid: Option<String>,
    /// Less than the minimum pre-roll remained when the cue was derived (still sent).
    pub late: bool,
}

/// Timing parameters for cue derivation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CueTiming {
    /// Program frame rate; splice points snap to this grid.
    pub frame_rate: FrameRate,
    /// Send cues this long before the splice point (M3 default 6 s).
    pub preroll_ns: i64,
    /// A cue sent with less lead than this is marked `late` (default 4 s).
    pub min_preroll_ns: i64,
    /// A cue whose splice point is not more than this far ahead is dropped as missed (default 1 s).
    pub min_lead_ns: i64,
}

impl Default for CueTiming {
    fn default() -> Self {
        Self {
            frame_rate: (25, 1),
            preroll_ns: 6_000_000_000,
            min_preroll_ns: 4_000_000_000,
            min_lead_ns: 1_000_000_000,
        }
    }
}

/// A cue that cannot be sent in time and is dropped (reported as `CueMissed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissedCue {
    /// Event id.
    pub event_id: u32,
    /// Owning item.
    pub item_id: String,
    /// Index in the item's cue list.
    pub cue_index: usize,
    /// Frame-aligned splice point, ns.
    pub at_ns: i64,
    /// How far ahead the splice point was when derived, ns (<= `min_lead_ns`).
    pub lead_ns: i64,
}

/// Outcome of deriving one cue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CuePlan {
    /// Send this cue.
    Send(CueDecision),
    /// Too late; dropped.
    Missed(MissedCue),
}

/// Build the [`CueDecision`] for an absolute cue: frame-aligned splice point,
/// `send_by = at - preroll` (not clamped, `late = false`).
pub fn cue_decision(abs: &AbsoluteCue, timing: &CueTiming) -> CueDecision {
    let at_ns = quantize_to_frame_ns(abs.at_ns, timing.frame_rate);
    let ms_to_ns = |ms: u64| {
        i64::try_from(ms)
            .unwrap_or(i64::MAX)
            .saturating_mul(1_000_000)
    };
    let (kind, duration_ns, auto_return, segmentation_type_id, upid) = match &abs.cue {
        Scte35Cue::SpliceOut {
            duration_ms,
            auto_return,
            ..
        } => (
            SpliceKind::Out,
            duration_ms.map(ms_to_ns),
            *auto_return,
            None,
            None,
        ),
        Scte35Cue::SpliceIn { .. } => (SpliceKind::In, None, false, None, None),
        Scte35Cue::TimeSignal {
            segmentation_type_id,
            upid,
            duration_ms,
            ..
        } => (
            SpliceKind::TimeSignal,
            duration_ms.map(ms_to_ns),
            false,
            Some(*segmentation_type_id),
            upid.clone(),
        ),
    };
    CueDecision {
        event_id: abs.cue.event_id(),
        item_id: abs.item_id.clone(),
        cue_index: abs.cue_index,
        kind,
        at_ns,
        send_by_ns: at_ns.saturating_sub(timing.preroll_ns),
        duration_ns,
        auto_return,
        segmentation_type_id,
        upid,
        late: false,
    }
}

/// Derive the cues of one item at clock time `now_ns`, sorted by `(at_ns, cue_index)`.
///
/// * splice point more than `preroll` ahead: sent at `at - preroll`;
/// * ahead by `min_lead..preroll`: `send_by_ns = now_ns` (immediately), `late` when the lead is below `min_preroll`;
/// * ahead by at most `min_lead` (or past): [`CuePlan::Missed`], never a malformed or past-dated section.
pub fn derive_cues(
    item: &PlaylistItem,
    item_start_ns: i64,
    item_end_ns: i64,
    timing: &CueTiming,
    now_ns: i64,
) -> Vec<CuePlan> {
    absolute_cues(item, item_start_ns, item_end_ns)
        .iter()
        .map(|abs| {
            let mut d = cue_decision(abs, timing);
            let lead = d.at_ns.saturating_sub(now_ns);
            if lead <= timing.min_lead_ns {
                return CuePlan::Missed(MissedCue {
                    event_id: d.event_id,
                    item_id: d.item_id,
                    cue_index: d.cue_index,
                    at_ns: d.at_ns,
                    lead_ns: lead,
                });
            }
            if d.send_by_ns < now_ns {
                d.send_by_ns = now_ns;
                d.late = lead < timing.min_preroll_ns;
            }
            CuePlan::Send(d)
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Section encoder
// ---------------------------------------------------------------------------------------------

/// `table_id` of a `splice_info_section`.
pub const TABLE_ID: u8 = 0xFC;
/// `splice_command_type` of `splice_insert`.
pub const CMD_SPLICE_INSERT: u8 = 0x05;
/// `splice_command_type` of `time_signal`.
pub const CMD_TIME_SIGNAL: u8 = 0x06;
/// `segmentation_upid_type` for a URI.
pub const UPID_TYPE_URI: u8 = 0x0F;

const PTS_MASK: u64 = (1u64 << 33) - 1;
const DURATION_MASK_40: u64 = (1u64 << 40) - 1;

/// CRC-32/MPEG-2: polynomial `0x04C11DB7`, init `0xFFFFFFFF`, no reflection, no final xor.
/// The CRC over a complete section including its CRC field is 0.
pub fn crc32_mpeg2(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Assemble a complete `splice_info_section` around a command and a descriptor loop.
fn build_section(
    pts_adjustment_90k: u64,
    command_type: u8,
    command: &[u8],
    descriptors: &[u8],
) -> Vec<u8> {
    // After section_length: 10 header bytes + command_type + command + loop length + loop + CRC.
    let section_length = 11 + command.len() + 2 + descriptors.len() + 4;
    debug_assert!(section_length <= 4093, "section too long");
    let adj = pts_adjustment_90k & PTS_MASK;
    let mut v = Vec::with_capacity(3 + section_length);
    v.push(TABLE_ID);
    // section_syntax_indicator 0, private_indicator 0, sap_type 3 (not specified), length hi.
    v.push(0x30 | ((section_length >> 8) as u8 & 0x0F));
    v.push(section_length as u8);
    v.push(0x00); // protocol_version
    v.push(((adj >> 32) & 1) as u8); // encrypted_packet 0, encryption_algorithm 0, pts_adjustment[32]
    v.extend_from_slice(&(adj as u32).to_be_bytes());
    v.push(0xFF); // cw_index (unused without encryption)
                  // tier 0xFFF (12 bits) + splice_command_length (12 bits)
    v.push(0xFF);
    v.push(0xF0 | ((command.len() >> 8) as u8 & 0x0F));
    v.push(command.len() as u8);
    v.push(command_type);
    v.extend_from_slice(command);
    v.extend_from_slice(&(descriptors.len() as u16).to_be_bytes());
    v.extend_from_slice(descriptors);
    let crc = crc32_mpeg2(&v);
    v.extend_from_slice(&crc.to_be_bytes());
    v
}

/// `splice_time()` with `time_specified_flag = 1`.
fn splice_time(pts_90k: u64) -> [u8; 5] {
    let p = pts_90k & PTS_MASK;
    let mut b = [0u8; 5];
    b[0] = 0xFE | ((p >> 32) & 1) as u8; // time_specified 1, reserved 111111, pts[32]
    b[1..].copy_from_slice(&(p as u32).to_be_bytes());
    b
}

/// Low-level `splice_insert` parameters in 90 kHz ticks (program splice, `splice_time` specified).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpliceInsert {
    /// `splice_event_id`.
    pub event_id: u32,
    /// `out_of_network_indicator`.
    pub out_of_network: bool,
    /// `splice_time.pts_time`, 33 bits.
    pub pts_time_90k: u64,
    /// `break_duration.duration`, 33 bits.
    pub duration_90k: Option<u64>,
    /// `break_duration.auto_return`.
    pub auto_return: bool,
    /// `unique_program_id`.
    pub unique_program_id: u16,
}

/// Encode a `splice_insert` section from low-level parameters.
pub fn encode_splice_insert(p: &SpliceInsert, pts_adjustment_90k: u64) -> Vec<u8> {
    let mut c = Vec::with_capacity(24);
    c.extend_from_slice(&p.event_id.to_be_bytes());
    c.push(0x7F); // splice_event_cancel_indicator 0, reserved
    let duration_flag = p.duration_90k.is_some();
    // out_of_network, program_splice_flag 1, duration_flag, splice_immediate 0, event_id_compliance 1, reserved 111
    c.push(((p.out_of_network as u8) << 7) | 0x40 | ((duration_flag as u8) << 5) | 0x08 | 0x07);
    c.extend_from_slice(&splice_time(p.pts_time_90k));
    if let Some(d) = p.duration_90k {
        let d = d & PTS_MASK;
        c.push(((p.auto_return as u8) << 7) | 0x7E | ((d >> 32) & 1) as u8);
        c.extend_from_slice(&(d as u32).to_be_bytes());
    }
    c.extend_from_slice(&p.unique_program_id.to_be_bytes());
    c.push(0); // avail_num
    c.push(0); // avails_expected
    build_section(pts_adjustment_90k, CMD_SPLICE_INSERT, &c, &[])
}

/// Segmentation types that carry `sub_segment_num` / `sub_segments_expected` (SCTE 35-2020 table 22).
fn has_sub_segments(type_id: u8) -> bool {
    matches!(type_id, 0x34 | 0x36 | 0x38 | 0x3A | 0x44 | 0x46)
}

/// Low-level `time_signal` parameters in 90 kHz ticks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeSignal<'a> {
    /// `segmentation_event_id`.
    pub event_id: u32,
    /// `splice_time.pts_time`, 33 bits.
    pub pts_time_90k: u64,
    /// `segmentation_duration`, 40 bits.
    pub duration_90k: Option<u64>,
    /// `segmentation_type_id`.
    pub segmentation_type_id: u8,
    /// UPID URI (type `0x0F`); `None` = `segmentation_upid_type` 0 (not used).
    pub upid: Option<&'a str>,
}

fn segmentation_descriptor_head(event_id: u32, cancel: bool) -> Vec<u8> {
    let mut d = vec![0x02, 0x00]; // splice_descriptor_tag, descriptor_length (patched)
    d.extend_from_slice(b"CUEI");
    d.extend_from_slice(&event_id.to_be_bytes());
    d.push(if cancel { 0xFF } else { 0x7F }); // segmentation_event_cancel_indicator, reserved
    d
}

fn finish_descriptor(mut d: Vec<u8>) -> Vec<u8> {
    d[1] = (d.len() - 2) as u8;
    d
}

/// Encode a `time_signal` section from low-level parameters.
pub fn encode_time_signal(p: &TimeSignal<'_>, pts_adjustment_90k: u64) -> Vec<u8> {
    let mut d = segmentation_descriptor_head(p.event_id, false);
    // program_segmentation_flag 1, segmentation_duration_flag, delivery_not_restricted_flag 1, reserved 11111
    d.push(0x80 | ((p.duration_90k.is_some() as u8) << 6) | 0x20 | 0x1F);
    if let Some(dur) = p.duration_90k {
        d.extend_from_slice(&(dur & DURATION_MASK_40).to_be_bytes()[3..]);
    }
    match p.upid {
        Some(u) => {
            let bytes = &u.as_bytes()[..u.len().min(MAX_UPID_BYTES)];
            d.push(UPID_TYPE_URI);
            d.push(bytes.len() as u8);
            d.extend_from_slice(bytes);
        }
        None => {
            d.push(0x00);
            d.push(0x00);
        }
    }
    d.push(p.segmentation_type_id);
    d.push(0); // segment_num
    d.push(0); // segments_expected
    if has_sub_segments(p.segmentation_type_id) {
        d.push(0); // sub_segment_num
        d.push(0); // sub_segments_expected
    }
    let d = finish_descriptor(d);
    build_section(
        pts_adjustment_90k,
        CMD_TIME_SIGNAL,
        &splice_time(p.pts_time_90k),
        &d,
    )
}

/// Encode the `splice_info_section` for a cue.
///
/// `splice_pts_90k` is the value written to `splice_time.pts_time` (33 bits); the effective splice
/// PTS is `pts_time + pts_adjustment`. M3 uses `pts_adjustment_90k = 0` and the output PTS of the
/// IDR frame at `cue.at_ns`. Durations are converted ns -> 90 kHz ticks (rounded to nearest).
pub fn encode_section(cue: &CueDecision, splice_pts_90k: u64, pts_adjustment_90k: u64) -> Vec<u8> {
    let duration_90k = cue.duration_ns.map(ns_to_90k);
    match cue.kind {
        SpliceKind::Out | SpliceKind::In => encode_splice_insert(
            &SpliceInsert {
                event_id: cue.event_id,
                out_of_network: cue.kind == SpliceKind::Out,
                pts_time_90k: splice_pts_90k,
                duration_90k: if cue.kind == SpliceKind::Out {
                    duration_90k
                } else {
                    None
                },
                auto_return: cue.kind == SpliceKind::Out && cue.auto_return,
                unique_program_id: 0,
            },
            pts_adjustment_90k,
        ),
        SpliceKind::TimeSignal => encode_time_signal(
            &TimeSignal {
                event_id: cue.event_id,
                pts_time_90k: splice_pts_90k,
                duration_90k,
                segmentation_type_id: cue.segmentation_type_id.unwrap_or(0x00),
                upid: cue.upid.as_deref(),
            },
            pts_adjustment_90k,
        ),
    }
}

/// `splice_insert` with `splice_event_cancel_indicator = 1` for `event_id` (cancels an Out/In cue).
pub fn encode_cancel(event_id: u32) -> Vec<u8> {
    let mut c = Vec::with_capacity(5);
    c.extend_from_slice(&event_id.to_be_bytes());
    c.push(0xFF); // splice_event_cancel_indicator 1, reserved
    build_section(0, CMD_SPLICE_INSERT, &c, &[])
}

/// `time_signal` carrying a `segmentation_descriptor` with `segmentation_event_cancel_indicator = 1`
/// (cancels a time-signal cue; `splice_time` unspecified).
pub fn encode_time_signal_cancel(event_id: u32) -> Vec<u8> {
    let d = finish_descriptor(segmentation_descriptor_head(event_id, true));
    build_section(0, CMD_TIME_SIGNAL, &[0x7F], &d) // time_specified_flag 0, reserved
}

/// Cancel section for a cue of the given kind.
pub fn encode_cancel_for(kind: SpliceKind, event_id: u32) -> Vec<u8> {
    match kind {
        SpliceKind::Out | SpliceKind::In => encode_cancel(event_id),
        SpliceKind::TimeSignal => encode_time_signal_cancel(event_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TamsRef;
    use uuid::Uuid;

    fn item(cues: Vec<Scte35Cue>) -> PlaylistItem {
        PlaylistItem {
            id: "a".into(),
            title: None,
            start_time: None,
            tams: TamsRef {
                store: "http://x".into(),
                flow_id: Uuid::from_u128(1),
                audio_flows: vec![],
                subtitle_flows: vec![],
                timerange: "[0:0_10:0)".into(),
                live_edge: false,
            },
            scte35: cues,
            duration_ms: None,
            on_overrun: None,
        }
    }

    #[test]
    fn absolute_positions_sorted() {
        let it = item(vec![
            Scte35Cue::SpliceIn {
                event_id: 1,
                anchor: CueAnchor::ItemEnd,
                offset_ms: 0,
            },
            Scte35Cue::SpliceOut {
                event_id: 1,
                anchor: CueAnchor::ItemEnd,
                offset_ms: -5000,
                duration_ms: Some(1000),
                auto_return: true,
            },
        ]);
        let c = absolute_cues(&it, 100_000_000_000, 110_000_000_000);
        assert_eq!(c[0].at_ns, 105_000_000_000);
        assert_eq!(c[0].cue_index, 1);
        assert_eq!(c[1].at_ns, 110_000_000_000);
    }

    #[test]
    fn sanity_checks() {
        let dur = 10_000_000_000;
        let ok = Scte35Cue::SpliceOut {
            event_id: 1,
            anchor: CueAnchor::ItemEnd,
            offset_ms: -5000,
            duration_ms: Some(30_000),
            auto_return: true,
        };
        assert!(ok.check(dur).is_ok());
        let far = Scte35Cue::SpliceIn {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 2 * 3600 * 1000,
        };
        assert!(far.check(dur).is_err());
        let huge = Scte35Cue::SpliceIn {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: i64::MIN,
        };
        assert!(huge.check(dur).is_err());
        let zero = Scte35Cue::SpliceOut {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            duration_ms: Some(0),
            auto_return: false,
        };
        assert!(zero.check(dur).is_err());
        let ar = Scte35Cue::SpliceOut {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            duration_ms: None,
            auto_return: true,
        };
        assert!(ar.check(dur).is_err());
        let up = Scte35Cue::TimeSignal {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            segmentation_type_id: 0x34,
            upid: Some(" ".into()),
            duration_ms: None,
        };
        assert!(up.check(dur).is_err());
    }
}

#[cfg(test)]
mod encoder_tests {
    use super::*;
    use crate::TamsRef;

    const S: i64 = 1_000_000_000;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // Golden vectors. Each was decoded with TSDuck (`tstabcomp --decompile`) and all fields
    // matched the parameters below; CRC-32/MPEG-2 is checked against a published SCTE-35 sample.
    const GOLDEN_OUT: &str =
        "fc3025000000000000fffff014054800008f7feffe7369c02efe0052ccf50000000000006229c950";
    const GOLDEN_IN: &str =
        "fc3020000000000000fffff00f05000000647f4fff001b77400000000000004ccc902c";
    const GOLDEN_TS34: &str = "fc303e000000000000fffff00506fe000dbba00028022643554549000000077fff00002932e00f1075726e3a6578616d706c653a61643a31340000000077691ec8";
    const GOLDEN_TS35: &str = "fc3037000000000000fffff00506fe002932e00021021f43554549000000077fbf0f1075726e3a6578616d706c653a61643a3135000015c31d25";
    const GOLDEN_CANCEL: &str = "fc3016000000000000fffff0050500000064ff000088041bec";
    const GOLDEN_TS_CANCEL: &str =
        "fc301d000000000000fffff001067f000b02094355454900000007ff412779a1";

    #[test]
    fn crc_matches_published_sample() {
        // splice_insert sample (event 0x4800008F, with avail descriptor) from public SCTE-35 material.
        let sample = hex("fc302f000000000000fffff014054800008f7feffe7369c02efe0052ccf500000000000a0008435545490000013562dba30a");
        assert_eq!(crc32_mpeg2(&sample), 0, "CRC over a whole section is 0");
        assert_eq!(crc32_mpeg2(&sample[..sample.len() - 4]), 0x62DB_A30A);
        assert_eq!(crc32_mpeg2(b"123456789"), 0x0376_E6E7); // CRC-32/MPEG-2 check value
    }

    #[test]
    fn splice_insert_out_matches_sample_command() {
        let sec = encode_splice_insert(
            &SpliceInsert {
                event_id: 0x4800_008F,
                out_of_network: true,
                pts_time_90k: 0x7369_C02E,
                duration_90k: Some(0x0052_CCF5),
                auto_return: true,
                unique_program_id: 0,
            },
            0,
        );
        assert_eq!(sec, hex(GOLDEN_OUT));
        // Command bytes are identical to the published sample's command (offsets 14..34).
        let sample = hex("fc302f000000000000fffff014054800008f7feffe7369c02efe0052ccf500000000000a0008435545490000013562dba30a");
        assert_eq!(&sec[14..34], &sample[14..34]);
        assert_eq!(crc32_mpeg2(&sec), 0);
    }

    #[test]
    fn splice_insert_in_with_33_bit_pts() {
        let sec = encode_splice_insert(
            &SpliceInsert {
                event_id: 100,
                out_of_network: false,
                pts_time_90k: 0x1_0000_0000 + 1_800_000,
                duration_90k: None,
                auto_return: false,
                unique_program_id: 0,
            },
            0,
        );
        assert_eq!(sec, hex(GOLDEN_IN));
        assert_eq!(crc32_mpeg2(&sec), 0);
    }

    #[test]
    fn time_signal_types_34_and_35_with_upid() {
        let a = encode_time_signal(
            &TimeSignal {
                event_id: 7,
                pts_time_90k: 900_000,
                duration_90k: Some(2_700_000),
                segmentation_type_id: 0x34,
                upid: Some("urn:example:ad:1"),
            },
            0,
        );
        assert_eq!(a, hex(GOLDEN_TS34));
        let b = encode_time_signal(
            &TimeSignal {
                event_id: 7,
                pts_time_90k: 2_700_000,
                duration_90k: None,
                segmentation_type_id: 0x35,
                upid: Some("urn:example:ad:1"),
            },
            0,
        );
        assert_eq!(b, hex(GOLDEN_TS35));
        assert_eq!(crc32_mpeg2(&a), 0);
        assert_eq!(crc32_mpeg2(&b), 0);
    }

    #[test]
    fn cancel_sections() {
        assert_eq!(encode_cancel(100), hex(GOLDEN_CANCEL));
        assert_eq!(encode_time_signal_cancel(7), hex(GOLDEN_TS_CANCEL));
        assert_eq!(encode_cancel_for(SpliceKind::Out, 100), encode_cancel(100));
        assert_eq!(encode_cancel_for(SpliceKind::In, 100), encode_cancel(100));
        assert_eq!(
            encode_cancel_for(SpliceKind::TimeSignal, 7),
            encode_time_signal_cancel(7)
        );
    }

    #[test]
    fn pts_adjustment_is_written_with_33_bits() {
        let sec = encode_cancel(1);
        assert_eq!(&sec[4..9], &[0, 0, 0, 0, 0]);
        let cue = CueDecision {
            event_id: 1,
            item_id: "a".into(),
            cue_index: 0,
            kind: SpliceKind::In,
            at_ns: 0,
            send_by_ns: 0,
            duration_ns: None,
            auto_return: false,
            segmentation_type_id: None,
            upid: None,
            late: false,
        };
        let sec = encode_section(&cue, 1000, 0x1_8000_0001);
        assert_eq!(&sec[4..9], &[0x01, 0x80, 0x00, 0x00, 0x01]);
        assert_eq!(crc32_mpeg2(&sec), 0);
    }

    fn tams() -> TamsRef {
        TamsRef {
            store: "http://x".into(),
            flow_id: uuid::Uuid::from_u128(1),
            timerange: "[0:0_30:0)".into(),
            ..Default::default()
        }
    }

    fn cue_item() -> PlaylistItem {
        PlaylistItem {
            id: "A".into(),
            tams: tams(),
            scte35: vec![
                Scte35Cue::SpliceOut {
                    event_id: 100,
                    anchor: CueAnchor::ItemEnd,
                    offset_ms: -10_000,
                    duration_ms: Some(15_000),
                    auto_return: true,
                },
                Scte35Cue::TimeSignal {
                    event_id: 7,
                    anchor: CueAnchor::ItemStart,
                    offset_ms: 20_005, // not on the 25 fps grid: snaps to 20.000 s
                    segmentation_type_id: 0x34,
                    upid: Some("urn:example:ad:1".into()),
                    duration_ms: Some(30_000),
                },
            ],
            ..Default::default()
        }
    }

    #[test]
    fn encode_section_from_cue_decision_matches_low_level() {
        let plans = derive_cues(&cue_item(), 0, 30 * S, &CueTiming::default(), 0);
        let CuePlan::Send(out) = &plans[0] else {
            panic!()
        };
        assert_eq!(out.kind, SpliceKind::Out);
        assert_eq!(out.at_ns, 20 * S);
        assert_eq!(out.send_by_ns, 14 * S);
        let pts = 20 * 90_000;
        assert_eq!(
            encode_section(out, pts, 0),
            encode_splice_insert(
                &SpliceInsert {
                    event_id: 100,
                    out_of_network: true,
                    pts_time_90k: pts,
                    duration_90k: Some(15 * 90_000),
                    auto_return: true,
                    unique_program_id: 0
                },
                0
            )
        );
        let CuePlan::Send(ts) = &plans[1] else {
            panic!()
        };
        assert_eq!(ts.kind, SpliceKind::TimeSignal);
        assert_eq!(ts.segmentation_type_id, Some(0x34));
        assert_eq!(ts.duration_ns, Some(30 * S));
        assert!(!ts.late);
    }

    #[test]
    fn derivation_snaps_to_frame_grid() {
        let plans = derive_cues(&cue_item(), 100 * S, 130 * S, &CueTiming::default(), 0);
        let CuePlan::Send(ts) = &plans[1] else {
            panic!()
        };
        // 100 s + 20.005 s -> nearest 40 ms frame boundary = 120.000 s (offset sorted: out at 120 s first).
        assert_eq!(ts.at_ns % 40_000_000, 0);
        assert_eq!(ts.at_ns, 120 * S);
    }

    #[test]
    fn late_and_missed_cues() {
        let item = PlaylistItem {
            id: "B".into(),
            tams: tams(),
            scte35: vec![Scte35Cue::SpliceIn {
                event_id: 5,
                anchor: CueAnchor::ItemStart,
                offset_ms: 10_000,
            }],
            ..Default::default()
        };
        let t = CueTiming::default();
        // 10 s ahead: normal, sent at at - 6 s.
        let CuePlan::Send(d) = &derive_cues(&item, 0, 30 * S, &t, 0)[0] else {
            panic!()
        };
        assert_eq!((d.send_by_ns, d.late), (4 * S, false));
        // 5 s ahead: sent immediately, 5 s >= min preroll 4 s -> not late.
        let CuePlan::Send(d) = &derive_cues(&item, 0, 30 * S, &t, 5 * S)[0] else {
            panic!()
        };
        assert_eq!((d.send_by_ns, d.late), (5 * S, false));
        // 3 s ahead: sent immediately and marked late.
        let CuePlan::Send(d) = &derive_cues(&item, 0, 30 * S, &t, 7 * S)[0] else {
            panic!()
        };
        assert_eq!((d.send_by_ns, d.late), (7 * S, true));
        // exactly 1 s ahead or past: dropped.
        for now in [9 * S, 10 * S, 12 * S] {
            let p = &derive_cues(&item, 0, 30 * S, &t, now)[0];
            assert!(
                matches!(p, CuePlan::Missed(m) if m.at_ns == 10 * S),
                "now={now}"
            );
        }
    }

    #[test]
    fn upid_length_is_bounded() {
        let long = "x".repeat(MAX_UPID_BYTES + 50);
        let sec = encode_time_signal(
            &TimeSignal {
                event_id: 1,
                pts_time_90k: 0,
                duration_90k: None,
                segmentation_type_id: 0x34,
                upid: Some(&long),
            },
            0,
        );
        assert_eq!(crc32_mpeg2(&sec), 0);
        assert!(sec.len() < 4096);
        let cue = Scte35Cue::TimeSignal {
            event_id: 1,
            anchor: CueAnchor::ItemStart,
            offset_ms: 0,
            segmentation_type_id: 0x34,
            upid: Some(long),
            duration_ms: None,
        };
        assert!(cue.check(10 * S).is_err());
    }
}
