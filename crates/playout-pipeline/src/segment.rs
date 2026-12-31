//! `SegmentClip`: plays a [`ResolvedClip`] (MPEG-TS segments behind presigned URLs).
//!
//! ```text
//!  fetch thread                     decode thread                       engine
//!  HTTP GET (failover, retry) --->  per segment:                 --->  bounded video / audio
//!  read-ahead of a few segments     appsrc -> decodebin3 -> appsinks     queues (as ClipDecoder)
//!                                   map timestamps -> clip timeline
//! ```
//!
//! # Timestamps
//!
//! Every segment is decoded in its own short-lived pipeline, so a discontinuity between
//! segments (different PTS base, PCR/continuity-counter reset, a missing segment) can
//! never confuse a decoder. A decoded buffer with object timestamp `pts` is placed on
//! the flow timeline at `pts + ts_offset_ns` (TAMS `ts_offset`); `object_range_ns`, when
//! present, limits the used part of the object (object time).
//!
//! A missing TAMS `ts_offset` arrives as 0. Some writers put object timestamps that are
//! not on the flow timeline (e.g. a recorder's own PTS base) and still omit `ts_offset`.
//! So when `ts_offset_ns == 0`, there is no `object_range_ns`, and the first container
//! PTS (video, else audio; after the 33-bit wrap alignment) is further from the segment's
//! flow start than a tolerance (the segment duration, at least 1 s), the offset is derived
//! as `start_ns - first_pts` and applied to video and audio alike (A/V alignment inside
//! the object is kept). This is logged at `warn` once per segment. An explicit non-zero
//! `ts_offset` is never overridden, and PTS within the tolerance are used as they are.
//!
//! A segment whose decoded media all falls outside the clip window (or the object range)
//! fails with a reason naming the first PTS, the flow start and the offset used, so a
//! timestamp mismatch is not mistaken for undecodable data.
//!
//! # Frame-exact trim
//!
//! The flow video grid is `anchor + j * frame_duration` (anchor = start of the first
//! segment, exact rational arithmetic, no drift for NTSC rates). The clip covers the
//! frames `j0..j1` with `anchor + j*fd` in `[in_ns, out_ns)` (1 ms tolerance for 90 kHz
//! timestamp rounding), i.e. exactly `j1 - j0` frames. Decoded frames are slotted by
//! their grid index: frames before/after the window are dropped, duplicates dropped, and
//! a hole (lost frames, dead segment) is filled with black frames, so the queue always
//! delivers exactly `j1 - j0` frames and the engine's PTS grid never sees a gap.
//!
//! # Audio at the cut
//!
//! Audio is trimmed at sample precision to `[in_ns, out_ns)` (the matching span, not the
//! video frame span): the first/last decoded AAC frame is cut mid-frame, samples are
//! positioned by their timestamps, overlaps between segments are dropped and gaps are
//! filled with silence. The queue therefore delivers exactly
//! `round((out-in) * rate)` samples. There is no cross-fade: the cut is hard, at the
//! sample, and the engine pads the final partial 1024-sample chunk with silence.
//!
//! # Failures
//!
//! A segment that cannot be fetched (all URLs, all rounds) or decoded is filled with black
//! and silence for its span, counted (`segments_failed`, fill counters), logged without URL
//! query strings, and playback continues with the next segment. A format mismatch in the
//! decoded caps fails the whole clip (the engine fills the program and moves on).

use crate::clip::{
    check_caps, validate_flow_format, AudioInfo, ClipDecoder, ClipError, ClipSpec, MediaInfo,
    SinkCheck, VideoInfo,
};
use crate::engine::{ClipOpen, ClipSource, NextClip, OpenCtx};
use crate::format::ProgramFormat;
use crate::http::{redact_text, HttpConfig, SegmentFetcher, UrlRefresh};
use crate::queue::BoundedQueue;
use crate::status::{EventKind, StatusHandle};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use playout_core::{MediaSegment, ResolvedClip};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Tolerance for timestamp rounding (90 kHz PTS, ns conversion), well below a frame.
const TOL_NS: i64 = 1_000_000;
/// Audio discontinuities up to this many samples (one AAC frame; ffmpeg-cut segments leave
/// such gaps at boundaries) are bridged with silence without counting them as fill.
const AUDIO_GAP_COUNT_THRESHOLD: i64 = 1024;
/// A segment in which no audio/video stream shows up within this long is dead.
const NO_STREAM_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct SegmentConfig {
    pub http: HttpConfig,
    /// Segments downloaded ahead of the one being decoded.
    pub read_ahead: usize,
    /// Give up on a clip that has not buffered data this long after opening.
    pub preroll_timeout: Duration,
    /// A segment whose decode makes no progress for this long is declared dead.
    pub stall_timeout: Duration,
}

impl Default for SegmentConfig {
    fn default() -> Self {
        Self {
            http: HttpConfig::default(),
            read_ahead: 3,
            preroll_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(20),
        }
    }
}

/// Plays one resolved clip (optionally looping it). The playlist sequencer is
/// [`crate::SchedulerDriver`]; this type is the building block and a simple `ClipSource`.
pub struct SegmentClip {
    clip: ResolvedClip,
    cfg: SegmentConfig,
    looping: bool,
    served: bool,
}

impl SegmentClip {
    pub fn new(clip: ResolvedClip, looping: bool) -> Self {
        Self {
            clip,
            cfg: SegmentConfig::default(),
            looping,
            served: false,
        }
    }

    pub fn with_config(mut self, cfg: SegmentConfig) -> Self {
        self.cfg = cfg;
        self
    }
}

impl ClipSource for SegmentClip {
    fn next_clip(&mut self) -> Option<NextClip> {
        if self.served && !self.looping {
            return None;
        }
        self.served = true;
        let clip = self.clip.clone();
        let cfg = self.cfg.clone();
        Some(NextClip::Open(ClipOpen {
            label: item_label(&clip.item_id),
            item_id: Some(clip.item_id.clone()),
            index: Some(0),
            open: Box::new(move |ctx| open_clip(&clip, ctx, &cfg)),
        }))
    }
}

pub(crate) fn item_label(item_id: &str) -> String {
    format!("item:{item_id}")
}

// ---------------------------------------------------------------------------------
// Timeline arithmetic (pure)
// ---------------------------------------------------------------------------------

fn ceil_div(a: i128, b: i128) -> i128 {
    -((-a).div_euclid(b))
}

/// Maps flow timestamps to clip-relative video frame / audio sample indices.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeline {
    num: i128,
    den: i128,
    rate: i128,
    anchor: i64,
    in_ns: i64,
    out_ns: i64,
    j0: i64,
    j1: i64,
}

impl Timeline {
    pub(crate) fn new(fmt: &ProgramFormat, anchor: i64, in_ns: i64, out_ns: i64) -> Self {
        let mut t = Self {
            num: fmt.fps_num as i128,
            den: fmt.fps_den as i128,
            rate: fmt.sample_rate as i128,
            anchor,
            in_ns,
            out_ns,
            j0: 0,
            j1: 0,
        };
        t.j0 = t.first_j(in_ns);
        t.j1 = t.first_j(out_ns).max(t.j0);
        t
    }

    /// Smallest grid index j with `anchor + j*fd >= t` (within tolerance).
    fn first_j(&self, t: i64) -> i64 {
        let x = (t as i128 - self.anchor as i128 - TOL_NS as i128) * self.num;
        ceil_div(x, self.den * 1_000_000_000) as i64
    }

    /// Nearest grid index of a timestamp.
    fn nearest_j(&self, ts: i64) -> i64 {
        let x = (ts as i128 - self.anchor as i128) * self.num;
        let d = self.den * 1_000_000_000;
        (2 * x + d).div_euclid(2 * d) as i64
    }

    /// Exact number of video frames of the clip.
    pub(crate) fn frames(&self) -> i64 {
        self.j1 - self.j0
    }

    /// Clip-relative frame index of a decoded frame timestamp (may be out of range).
    pub(crate) fn frame_of(&self, ts: i64) -> i64 {
        self.nearest_j(ts) - self.j0
    }

    /// Number of clip frames that start before flow time `t`.
    pub(crate) fn frames_before(&self, t: i64) -> i64 {
        (self.first_j(t) - self.j0).clamp(0, self.frames())
    }

    /// Exact number of audio samples of the clip.
    pub(crate) fn samples(&self) -> i64 {
        self.sample_at(self.out_ns).max(0)
    }

    /// Clip-relative sample index of flow time `t`.
    pub(crate) fn sample_at(&self, t: i64) -> i64 {
        let x = (t as i128 - self.in_ns as i128) * self.rate;
        let d = 1_000_000_000i128;
        (2 * x + d).div_euclid(2 * d) as i64
    }

    pub(crate) fn samples_before(&self, t: i64) -> i64 {
        self.sample_at(t).clamp(0, self.samples())
    }
}

// ---------------------------------------------------------------------------------
// Per-stream output state
// ---------------------------------------------------------------------------------

struct VideoOut {
    tl: Timeline,
    q: Arc<BoundedQueue<gst::Buffer>>,
    black: gst::Buffer,
    next_k: i64,
    /// Frames delivered by the current segment.
    seg_frames: u64,
    aborted: bool,
    status: StatusHandle,
    label: String,
}

impl VideoOut {
    fn push(&mut self, buf: gst::Buffer) -> bool {
        if self.aborted {
            return false;
        }
        if !self.q.push(buf) {
            self.aborted = true;
            return false;
        }
        self.next_k += 1;
        true
    }

    fn fill_black(&mut self, n: i64) {
        if n <= 0 {
            return;
        }
        tracing::warn!(clip = %self.label, frames = n, at_frame = self.next_k, "filling black frames");
        for _ in 0..n {
            if !self.push(self.black.copy()) {
                return;
            }
        }
        self.status.update(|s| s.fill_video_frames += n as u64);
    }

    /// Fills black up to (exclusive) clip frame `k_end`.
    fn fill_to(&mut self, k_end: i64) {
        let n = k_end.min(self.tl.frames()) - self.next_k;
        self.fill_black(n);
    }

    /// Returns false when the clip was aborted.
    fn on_frame(&mut self, ts: i64, buf: gst::Buffer) -> bool {
        if self.aborted {
            return false;
        }
        let k = self.tl.frame_of(ts);
        if k < 0 || k >= self.tl.frames() || k < self.next_k {
            return true; // outside the trim window, or an overlap/duplicate
        }
        if k > self.next_k {
            self.fill_black(k - self.next_k);
        }
        self.seg_frames += 1;
        self.push(buf)
    }
}

struct AudioOut {
    tl: Timeline,
    q: Arc<BoundedQueue<gst::Buffer>>,
    bytes_per_sample: usize,
    next_s: i64,
    seg_samples: u64,
    seen: bool,
    aborted: bool,
    status: StatusHandle,
    label: String,
}

impl AudioOut {
    fn push(&mut self, data: Vec<u8>, samples: i64) -> bool {
        if self.aborted {
            return false;
        }
        if !self.q.push(gst::Buffer::from_mut_slice(data)) {
            self.aborted = true;
            return false;
        }
        self.next_s += samples;
        true
    }

    fn fill_silence(&mut self, n: i64, counted: bool) {
        if n <= 0 {
            return;
        }
        if counted {
            tracing::warn!(clip = %self.label, samples = n, at_sample = self.next_s, "filling silence");
            self.status
                .update(|s| s.fill_audio_chunks += (n as u64).div_ceil(1024));
        }
        let mut left = n;
        while left > 0 {
            // Same granularity as decoded AAC buffers, so the engine's pre-roll threshold
            // (counted in buffers) is reached by a fill as by real audio.
            let c = left.min(1024);
            if !self.push(vec![0u8; c as usize * self.bytes_per_sample], c) {
                return;
            }
            left -= c;
        }
    }

    fn fill_to(&mut self, s_end: i64, counted: bool) {
        let n = s_end.min(self.tl.samples()) - self.next_s;
        self.fill_silence(n, counted);
    }

    /// `limit`: sample range (clip-relative) the object range allows, if restricted.
    fn on_audio(&mut self, ts: Option<i64>, data: &[u8], limit: Option<(i64, i64)>) -> bool {
        if self.aborted {
            return false;
        }
        let bps = self.bytes_per_sample;
        let n = (data.len() / bps) as i64;
        let total = self.tl.samples();
        let mut s0 = ts.map_or(self.next_s, |t| self.tl.sample_at(t));
        let mut s1 = s0 + n;
        let mut off = 0i64;
        if let Some((lo, hi)) = limit {
            if lo > s0 {
                off += lo - s0;
                s0 = lo;
            }
            s1 = s1.min(hi);
        }
        if s0 < self.next_s {
            off += self.next_s - s0;
            s0 = self.next_s;
        }
        s1 = s1.min(total);
        if s0 >= s1 {
            return true;
        }
        if s0 > self.next_s {
            let gap = s0 - self.next_s;
            self.fill_silence(gap, gap > AUDIO_GAP_COUNT_THRESHOLD);
        }
        let len = s1 - s0;
        let from = off as usize * bps;
        let to = from + len as usize * bps;
        self.seen = true;
        self.seg_samples += len as u64;
        self.push(data[from..to].to_vec(), len)
    }
}

// ---------------------------------------------------------------------------------
// Shared control state
// ---------------------------------------------------------------------------------

struct Ctl {
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    /// Number of appsink callbacks currently blocked pushing into a full queue.
    blocked: AtomicI32,
    /// Streams found in the segment being decoded.
    branches: AtomicI32,
    /// Audio/video streams decodebin3 will expose for the segment (-1 = not known yet).
    expected: AtomicI32,
    /// Branches whose appsink has seen EOS.
    branches_eos: AtomicI32,
    /// Video frames decoded by the current segment (delivered or dropped).
    decoded_frames: AtomicU64,
    /// Audio samples decoded by the current segment (delivered or dropped).
    decoded_samples: AtomicU64,
    first_segment_done: AtomicBool,
    last_activity: Mutex<Instant>,
}

impl Ctl {
    fn touch(&self) {
        *self.last_activity.lock().unwrap() = Instant::now();
    }

    fn set_fatal(&self, msg: String) {
        let mut e = self.error.lock().unwrap();
        if e.is_none() {
            *e = Some(msg);
        }
    }

    fn fatal(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

struct BlockedGuard<'a>(&'a Ctl);

impl<'a> BlockedGuard<'a> {
    fn new(c: &'a Ctl) -> Self {
        c.blocked.fetch_add(1, Ordering::AcqRel);
        Self(c)
    }
}

impl Drop for BlockedGuard<'_> {
    fn drop(&mut self) {
        self.0.blocked.fetch_sub(1, Ordering::AcqRel);
        self.0.touch();
    }
}

// ---------------------------------------------------------------------------------
// Opening a clip
// ---------------------------------------------------------------------------------

/// Validates, then starts the fetch and decode threads and waits until the first data is
/// buffered (pre-roll), so the engine can take the clip on air without a gap.
/// Blocking; the engine calls it on its clip-open thread.
pub fn open_clip(
    clip: &ResolvedClip,
    ctx: &OpenCtx,
    cfg: &SegmentConfig,
) -> Result<ClipDecoder, ClipError> {
    open_clip_with(clip, ctx, cfg, None)
}

/// As [`open_clip`], with a callback that supplies fresh URLs for a segment whose
/// presigned URLs were rejected as expired (401/403).
pub fn open_clip_with(
    clip: &ResolvedClip,
    ctx: &OpenCtx,
    cfg: &SegmentConfig,
    refresh: Option<UrlRefresh>,
) -> Result<ClipDecoder, ClipError> {
    let label = item_label(&clip.item_id);
    let fmt = ctx.format;
    let derr = |msg: String| ClipError::Decode {
        uri: label.clone(),
        msg,
    };
    validate_flow_format(&label, &clip.format, &fmt)?;
    if clip.out_ns <= clip.in_ns {
        return Err(derr("empty trim: out is not after in".into()));
    }
    let segs: Vec<MediaSegment> = clip
        .segments
        .iter()
        .filter(|s| s.end_ns > clip.in_ns && s.start_ns < clip.out_ns)
        .cloned()
        .collect();
    let Some(first) = segs.first() else {
        return Err(derr("no segment covers the requested range".into()));
    };
    let tl = Timeline::new(&fmt, first.start_ns, clip.in_ns, clip.out_ns);
    if tl.frames() <= 0 {
        return Err(derr("trim range contains no video frame".into()));
    }
    gst::init().map_err(|e| derr(e.to_string()))?;

    let vq = Arc::new(BoundedQueue::new(ctx.queues.video_frames(&fmt)));
    let aq = Arc::new(BoundedQueue::new(ctx.queues.audio_buffers));
    let error = Arc::new(Mutex::new(None::<String>));
    let stop = Arc::new(AtomicBool::new(false));
    let ctl = Arc::new(Ctl {
        stop: stop.clone(),
        error: error.clone(),
        blocked: AtomicI32::new(0),
        branches: AtomicI32::new(0),
        expected: AtomicI32::new(-1),
        branches_eos: AtomicI32::new(0),
        decoded_frames: AtomicU64::new(0),
        decoded_samples: AtomicU64::new(0),
        first_segment_done: AtomicBool::new(false),
        last_activity: Mutex::new(Instant::now()),
    });
    let v = Arc::new(Mutex::new(VideoOut {
        tl,
        q: vq.clone(),
        black: fmt.black_frame(),
        next_k: 0,
        seg_frames: 0,
        aborted: false,
        status: ctx.status.clone(),
        label: label.clone(),
    }));
    let a = Arc::new(Mutex::new(AudioOut {
        tl,
        q: aq.clone(),
        bytes_per_sample: fmt.channels as usize * crate::format::AUDIO_BYTES_PER_SAMPLE,
        next_s: 0,
        seg_samples: 0,
        seen: false,
        aborted: false,
        status: ctx.status.clone(),
        label: label.clone(),
    }));

    // Fetch thread: bounded read-ahead.
    let (tx, rx) = sync_channel::<Result<Vec<u8>, String>>(cfg.read_ahead.max(1));
    {
        let segs = segs.clone();
        let http = cfg.http.clone();
        let stop = stop.clone();
        let status = ctx.status.clone();
        std::thread::Builder::new()
            .name("segment-fetch".into())
            .spawn(move || fetch_loop(segs, http, stop, status, refresh, tx))
            .map_err(|e| derr(e.to_string()))?;
    }
    // Decode thread.
    {
        let (v, a, ctl) = (v.clone(), a.clone(), ctl.clone());
        let status = ctx.status.clone();
        let stall = cfg.stall_timeout;
        let label = label.clone();
        let item_id = clip.item_id.clone();
        let vq = vq.clone();
        let aq = aq.clone();
        std::thread::Builder::new()
            .name("segment-decode".into())
            .spawn(move || {
                decode_loop(
                    DecodeJob {
                        segs,
                        fmt,
                        stall,
                        label,
                        item_id,
                    },
                    rx,
                    &v,
                    &a,
                    &ctl,
                    &status,
                );
                vq.close();
                aq.close();
            })
            .map_err(|e| derr(e.to_string()))?;
    }

    let duration = gst::ClockTime::from_nseconds((clip.out_ns - clip.in_ns) as u64);
    let spec = ClipSpec {
        uri: label.clone(),
        trim_start: None,
        duration: Some(duration),
    };
    let info = MediaInfo {
        video: Some(VideoInfo {
            width: fmt.width,
            height: fmt.height,
            fps_num: fmt.fps_num as i32,
            fps_den: fmt.fps_den as i32,
        }),
        audio: Some(AudioInfo {
            sample_rate: fmt.sample_rate,
            channels: fmt.channels,
        }),
        duration: Some(duration),
    };
    let dec = ClipDecoder::external(
        spec,
        info,
        Some(vq.clone()),
        Some(aq.clone()),
        error.clone(),
        {
            let stop = stop.clone();
            Box::new(move || stop.store(true, Ordering::Release))
        },
    );

    // Pre-roll: wait for a little buffered data (same thresholds the engine uses).
    let want_v = ctx
        .queues
        .video_frames(&fmt)
        .min(20)
        .min(tl.frames() as usize);
    let want_a = ctx
        .queues
        .audio_buffers
        .min(30)
        .min((tl.samples() as usize).div_ceil(1024));
    let began = Instant::now();
    loop {
        if let Some(e) = ctl.fatal() {
            return Err(derr(e));
        }
        let v_ok = vq.len() >= want_v || vq.is_closed();
        let a_ok = aq.len() >= want_a || aq.is_closed();
        // Short clips / segments may never reach the thresholds: the first segment being
        // fully processed is enough to take the clip on air.
        if (v_ok && a_ok) || ctl.first_segment_done.load(Ordering::Acquire) {
            return Ok(dec);
        }
        if began.elapsed() > cfg.preroll_timeout {
            return Err(derr("no data within pre-roll timeout".into()));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn fetch_loop(
    segs: Vec<MediaSegment>,
    http: HttpConfig,
    stop: Arc<AtomicBool>,
    status: StatusHandle,
    refresh: Option<UrlRefresh>,
    tx: std::sync::mpsc::SyncSender<Result<Vec<u8>, String>>,
) {
    // The blocking client is created and dropped on this plain thread.
    let fetcher = SegmentFetcher::new(http);
    for seg in &segs {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let res = match &fetcher {
            Ok(f) => {
                let (res, counts) = f.fetch(seg, &stop, refresh.as_ref());
                if counts.retries + counts.failovers > 0 {
                    status.update(|s| {
                        s.segment_retries += counts.retries;
                        s.url_failovers += counts.failovers;
                    });
                }
                res.map_err(|e| redact_text(&e.to_string()))
            }
            Err(e) => Err(format!("http client unavailable: {e}")),
        };
        if tx.send(res).is_err() {
            return; // decode side gone (clip stopped)
        }
    }
}

struct DecodeJob {
    segs: Vec<MediaSegment>,
    fmt: ProgramFormat,
    stall: Duration,
    label: String,
    item_id: String,
}

fn decode_loop(
    job: DecodeJob,
    rx: Receiver<Result<Vec<u8>, String>>,
    v: &Arc<Mutex<VideoOut>>,
    a: &Arc<Mutex<AudioOut>>,
    ctl: &Arc<Ctl>,
    status: &StatusHandle,
) {
    for seg in &job.segs {
        if ctl.stop.load(Ordering::Acquire) || ctl.fatal().is_some() {
            return;
        }
        let fetched = match rx.recv() {
            Ok(r) => r,
            Err(_) => return,
        };
        let outcome = match fetched {
            Err(e) => Err(e),
            Ok(bytes) => decode_segment(seg, bytes, &job, v, a, ctl),
        };
        if ctl.stop.load(Ordering::Acquire) || ctl.fatal().is_some() {
            return;
        }
        ctl.first_segment_done.store(true, Ordering::Release);
        match outcome {
            Ok(()) => {
                // A segment that delivered fewer frames than its span: fill the tail.
                let mut v = v.lock().unwrap();
                let k_end = v.tl.frames_before(seg.end_ns);
                v.fill_to(k_end);
            }
            Err(reason) => {
                let reason = redact_text(&reason);
                tracing::error!(
                    clip = %job.label,
                    object_id = %seg.object_id,
                    error = %reason,
                    "segment failed; filling its span with black and silence"
                );
                let (k_end, s_end) = {
                    let v = v.lock().unwrap();
                    (
                        v.tl.frames_before(seg.end_ns),
                        v.tl.samples_before(seg.end_ns),
                    )
                };
                fill_both(v, a, k_end, s_end);
                status.update(|s| {
                    s.segments_failed += 1;
                    s.last_error =
                        Some(format!("{} segment {}: {reason}", job.label, seg.object_id));
                });
                status.push_event(
                    EventKind::SegmentFailed,
                    Some(job.item_id.clone()),
                    format!("segment {}: {reason}", seg.object_id),
                );
            }
        }
    }
    // Pad whatever is still missing so the clip has its exact length.
    let mut v = v.lock().unwrap();
    if v.next_k < v.tl.frames() {
        let n = v.tl.frames();
        v.fill_to(n);
    }
    drop(v);
    let mut a = a.lock().unwrap();
    let total = a.tl.samples();
    let counted = a.seen;
    a.fill_to(total, counted);
}

/// Fills video (black) and audio (silence) up to the given clip positions in small alternating
/// steps. The queues are bounded and the engine only takes the clip on air once it has buffered
/// both streams: filling one stream completely first could block on its full queue while the
/// other stream is still empty, so the clip would never become ready (start timeout).
fn fill_both(v: &Arc<Mutex<VideoOut>>, a: &Arc<Mutex<AudioOut>>, k_end: i64, s_end: i64) {
    const STEP_FRAMES: i64 = 5;
    loop {
        let (vd, ad) = {
            let mut vg = v.lock().unwrap();
            let step_samples =
                (vg.tl.rate * STEP_FRAMES as i128 * vg.tl.den / vg.tl.num.max(1)) as i64;
            let target = (vg.next_k + STEP_FRAMES).min(k_end);
            vg.fill_to(target);
            let vd = vg.aborted || vg.next_k >= k_end;
            drop(vg);
            let mut ag = a.lock().unwrap();
            let target = (ag.next_s + step_samples.max(1)).min(s_end);
            ag.fill_to(target, true);
            (vd, ag.aborted || ag.next_s >= s_end)
        };
        if vd && ad {
            return;
        }
        // Finish the stream that is not done yet without waiting for the other.
        if vd {
            a.lock().unwrap().fill_to(s_end, true);
            return;
        }
        if ad {
            v.lock().unwrap().fill_to(k_end);
            return;
        }
    }
}

// ---------------------------------------------------------------------------------
// Container timestamps
// ---------------------------------------------------------------------------------

/// Smallest PES PTS (ns, container time) of the video and audio streams of an MPEG-TS
/// object, read straight from the packets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TsPts {
    pub video_min: Option<i64>,
    pub audio_min: Option<i64>,
}

/// One 33-bit PTS wrap in nanoseconds (2^33 ticks of 90 kHz).
pub const PTS_WRAP_NS: i64 = (1i64 << 33) * 100_000 / 9;
/// An unwrapped PTS is only moved by whole wraps when that brings it within this of the expected
/// flow position; otherwise the stream is not on the flow timeline (modulo the wrap) and is left alone.
const WRAP_ALIGN_TOL_NS: i64 = 30_000_000_000;

/// Unwraps 33-bit 90 kHz PTS values on a monotonic basis: a jump of more than half a wrap
/// between consecutive values is a wrap (forwards) or a B-frame reorder across it (backwards).
#[derive(Debug, Default, Clone, Copy)]
struct PtsUnwrap {
    prev: Option<i64>,
    off: i64,
}

impl PtsUnwrap {
    const WRAP: i64 = 1 << 33;
    fn push(&mut self, pts: i64) -> i64 {
        if let Some(p) = self.prev {
            let d = pts - p;
            if d < -Self::WRAP / 2 {
                self.off += Self::WRAP;
            } else if d > Self::WRAP / 2 {
                self.off -= Self::WRAP;
            }
        }
        self.prev = Some(pts);
        pts + self.off
    }
}

/// Moves `raw` (container PTS in ns, possibly wrapped) by whole 33-bit wraps so it lies closest
/// to `expected` (the flow position the object should start at, minus `ts_offset`), but only if
/// that lands within [`WRAP_ALIGN_TOL_NS`] of it. Objects that start after the wrap carry small
/// PTS values while the flow timeline is still before it.
pub(crate) fn align_pts_to_expected(raw: i64, expected: i64) -> i64 {
    let k = (expected - raw + PTS_WRAP_NS / 2).div_euclid(PTS_WRAP_NS);
    let cand = raw + k * PTS_WRAP_NS;
    if k != 0 && (expected - cand).abs() <= WRAP_ALIGN_TOL_NS {
        cand
    } else {
        raw
    }
}

/// Scans MPEG-TS packets for PES headers and returns the lowest video / audio PTS.
///
/// The 33-bit PTS is unwrapped per stream on a monotonic basis, so an object whose PTS crosses
/// 2^33 reports the pre-wrap start (a value up to one wrap above the wrapped ones is fine);
/// see [`align_pts_to_expected`] for objects lying entirely after the wrap.
///
/// GStreamer's `tsdemux` does not output the container PTS: it rebases timestamps (on the
/// PCR), so with ffmpeg-made segments (PCR runs 0.7 s behind the PTS, segments cut from
/// a longer stream) decoded timestamps differ from the object timestamps that TAMS
/// `ts_offset` / `object_timerange` refer to. The first buffer of each stream is therefore
/// re-anchored to the container PTS found here.
pub fn scan_ts_pts(data: &[u8]) -> TsPts {
    let mut out = TsPts::default();
    let (mut uv, mut ua) = (PtsUnwrap::default(), PtsUnwrap::default());
    // Resynchronise on the first 0x47 that is followed by another one 188 bytes later.
    let Some(start) = (0..data.len().min(188 * 4))
        .find(|&i| data[i] == 0x47 && data.get(i + 188).is_none_or(|b| *b == 0x47))
    else {
        return out;
    };
    for pkt in data[start..].chunks_exact(188) {
        if pkt[0] != 0x47 || pkt[1] & 0x40 == 0 {
            continue; // not a payload unit start
        }
        let afc = (pkt[3] >> 4) & 3;
        let mut off = 4;
        if afc & 2 != 0 {
            off += 1 + pkt[4] as usize;
        }
        if afc & 1 == 0 || off + 14 > 188 {
            continue;
        }
        let pes = &pkt[off..];
        if pes[0] != 0 || pes[1] != 0 || pes[2] != 1 || pes[7] & 0x80 == 0 {
            continue;
        }
        let b = &pes[9..14];
        let pts = ((b[0] as i64 >> 1) & 7) << 30
            | (b[1] as i64) << 22
            | ((b[2] as i64) >> 1) << 15
            | (b[3] as i64) << 7
            | (b[4] as i64) >> 1;
        let (slot, un) = match pes[3] {
            0xE0..=0xEF => (&mut out.video_min, &mut uv),
            0xC0..=0xDF => (&mut out.audio_min, &mut ua),
            _ => continue,
        };
        let ns = un.push(pts) * 100_000 / 9;
        *slot = Some(slot.map_or(ns, |m| m.min(ns)));
    }
    out
}

// ---------------------------------------------------------------------------------
// One segment
// ---------------------------------------------------------------------------------

/// The `ts_offset` (ns) to place the object's media on the flow timeline: the explicit one,
/// or, when it is 0 without an object range and the first container PTS (already wrap
/// aligned; video, else audio) lies further than `max(segment duration, 1 s)` from the
/// segment's flow start, `start_ns - first_pts`.
pub(crate) fn effective_ts_offset(seg: &MediaSegment, raw: TsPts) -> i64 {
    if seg.ts_offset_ns != 0 || seg.object_range_ns.is_some() {
        return seg.ts_offset_ns;
    }
    let Some(first) = raw.video_min.or(raw.audio_min) else {
        return 0;
    };
    let tol = (seg.end_ns - seg.start_ns).max(1_000_000_000);
    let diff = seg.start_ns.saturating_sub(first);
    if diff.saturating_abs() > tol {
        diff
    } else {
        0
    }
}

fn fmt_ns(ns: i64) -> String {
    let sign = if ns < 0 { "-" } else { "" };
    let a = ns.unsigned_abs();
    format!(
        "{sign}{}.{:03}s",
        a / 1_000_000_000,
        a % 1_000_000_000 / 1_000_000
    )
}

/// Failure reason of a segment that delivered nothing. `decoded` = (video frames, audio
/// samples) that were decoded (and dropped, being outside the clip window / object range).
pub(crate) fn undelivered_reason(
    first_pts: Option<i64>,
    flow_start: i64,
    ts_offset: i64,
    decoded: (u64, u64),
) -> String {
    if decoded == (0, 0) {
        return "no decodable media in segment".into();
    }
    let first = first_pts.map_or_else(|| "unknown".to_string(), fmt_ns);
    format!(
        "decoded media lies outside the clip window ({} video frames, {} audio samples dropped; \
         first PTS {first}, flow start {}, ts_offset {})",
        decoded.0,
        decoded.1,
        fmt_ns(flow_start),
        fmt_ns(ts_offset)
    )
}

fn mk(factory: &str) -> Result<gst::Element, String> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| format!("element {factory}: {e}"))
}

/// Decodes one segment into the clip timeline. Err = the segment is dead (partial output
/// already delivered is kept; the caller fills the rest of its span).
fn decode_segment(
    seg: &MediaSegment,
    bytes: Vec<u8>,
    job: &DecodeJob,
    v: &Arc<Mutex<VideoOut>>,
    a: &Arc<Mutex<AudioOut>>,
    ctl: &Arc<Ctl>,
) -> Result<(), String> {
    v.lock().unwrap().seg_frames = 0;
    a.lock().unwrap().seg_samples = 0;
    ctl.touch();
    let mut raw = scan_ts_pts(&bytes);
    // An object lying after the 33-bit wrap carries small PTS while the flow position is
    // still before it: shift by whole wraps to the expected position.
    let expected = seg.start_ns - seg.ts_offset_ns;
    raw.video_min = raw.video_min.map(|m| align_pts_to_expected(m, expected));
    raw.audio_min = raw.audio_min.map(|m| align_pts_to_expected(m, expected));
    let ts_offset = effective_ts_offset(seg, raw);
    if ts_offset != seg.ts_offset_ns {
        tracing::warn!(
            object_id = %seg.object_id,
            first_pts_ns = raw.video_min.or(raw.audio_min).unwrap_or_default(),
            flow_start_ns = seg.start_ns,
            derived_ts_offset_ns = ts_offset,
            "object timestamps are not on the flow timeline and ts_offset is 0; deriving ts_offset from the segment start"
        );
    }
    ctl.branches.store(0, Ordering::Release);
    ctl.decoded_frames.store(0, Ordering::Release);
    ctl.decoded_samples.store(0, Ordering::Release);
    ctl.expected.store(-1, Ordering::Release);
    ctl.branches_eos.store(0, Ordering::Release);

    let pipeline = gst::Pipeline::new();
    let src = mk("appsrc")?;
    src.set_property(
        "caps",
        gst::Caps::builder("video/mpegts")
            .field("systemstream", true)
            .field("packetsize", 188i32)
            .build(),
    );
    src.set_property_from_str("format", "bytes");
    src.set_property_from_str("stream-type", "stream");
    src.set_property("max-bytes", 0u64);
    // Classic `decodebin`, not `decodebin3`: decodebin3 auto-selects the streams whose parser pad
    // exists when the first collection arrives (audio, typically) and ignores a later
    // SelectStreams once the input has ended, so the video pad was sometimes never exposed.
    // `decodebin` exposes every stream and signals `no-more-pads` deterministically.
    let dec = mk("decodebin")?;
    pipeline.add_many([&src, &dec]).map_err(|e| e.to_string())?;
    src.link(&dec).map_err(|e| e.to_string())?;

    let fmt = job.fmt;
    let range = seg.object_range_ns;
    let (v2, a2, ctl2) = (v.clone(), a.clone(), ctl.clone());
    let pipeline_weak = pipeline.downgrade();
    let trace: Arc<Mutex<Vec<String>>> = Arc::default();
    let t0 = Instant::now();
    let trace_pad = trace.clone();
    let (video_seen, audio_seen) = (
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    {
        let ctl_nmp = ctl.clone();
        let trace_nmp = trace.clone();
        dec.connect_no_more_pads(move |_| {
            let n = ctl_nmp.branches.load(Ordering::Acquire);
            trace_nmp.lock().unwrap().push(format!(
                "+{}ms no-more-pads branches={n}",
                t0.elapsed().as_millis()
            ));
            ctl_nmp.expected.store(n, Ordering::Release);
        });
    }
    dec.connect_pad_added(move |_, pad| {
        let Some(pipeline) = pipeline_weak.upgrade() else {
            return;
        };
        let name = pad
            .current_caps()
            .or_else(|| Some(pad.query_caps(None)))
            .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
            .unwrap_or_default();
        trace_pad.lock().unwrap().push(format!(
            "+{}ms pad-added {} {name}",
            t0.elapsed().as_millis(),
            pad.name()
        ));
        // Only the first video and the first audio stream are played.
        let first_of_kind = if name.starts_with("video/") {
            !video_seen.swap(true, Ordering::AcqRel)
        } else if name.starts_with("audio/") {
            !audio_seen.swap(true, Ordering::AcqRel)
        } else {
            false
        };
        let res = if !first_of_kind {
            Ok(())
        } else if name.starts_with("video/") {
            add_video_branch(
                &pipeline,
                pad,
                fmt,
                (ts_offset, raw.video_min),
                range,
                v2.clone(),
                ctl2.clone(),
            )
        } else if name.starts_with("audio/") {
            add_audio_branch(
                &pipeline,
                pad,
                fmt,
                (ts_offset, raw.audio_min),
                range,
                a2.clone(),
                ctl2.clone(),
            )
        } else {
            Ok(())
        };
        if let Err(e) = res {
            ctl2.set_fatal(format!("decoder setup for {}: {e}", pad.name()));
        }
    });

    let result = (|| -> Result<(), String> {
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| format!("cannot start decoder: {e}"))?;
        let appsrc = src
            .clone()
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| "appsrc downcast".to_string())?;
        appsrc
            .push_buffer(gst::Buffer::from_mut_slice(bytes))
            .map_err(|e| format!("cannot feed decoder: {e}"))?;
        let _ = appsrc.end_of_stream();
        let bus = pipeline.bus().ok_or("no bus")?;
        let mut eos_seen = false;
        loop {
            if ctl.stop.load(Ordering::Acquire) {
                return Err("stopped".into());
            }
            if let Some(f) = ctl.fatal() {
                return Err(f);
            }
            if let Some(m) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(50),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                match m.view() {
                    gst::MessageView::Eos(_) => {
                        eos_seen = true;
                        trace
                            .lock()
                            .unwrap()
                            .push(format!("+{}ms bus-eos", t0.elapsed().as_millis()));
                        let (exp, got) = (
                            ctl.expected.load(Ordering::Acquire),
                            ctl.branches_eos.load(Ordering::Acquire),
                        );
                        if exp > got {
                            tracing::warn!(
                                expected = exp,
                                drained = got,
                                "pipeline EOS before every stream was exposed and drained; waiting"
                            );
                        }
                    }
                    gst::MessageView::Error(e) => {
                        return Err(format!(
                            "decode error: {} ({})",
                            e.error(),
                            e.debug().unwrap_or_default()
                        ))
                    }
                    _ => {}
                }
            }
            // The pipeline posts EOS as soon as every sink *added so far* is at EOS. The
            // sinks are added dynamically (one per stream, as decodebin3 exposes its pads),
            // so a stream exposed late (the video pad often is) can be missing from that
            // count: the segment is only complete when every expected stream has drained.
            let expected = ctl.expected.load(Ordering::Acquire);
            if expected >= 0 {
                if ctl.branches_eos.load(Ordering::Acquire) >= expected {
                    return Ok(());
                }
            } else if eos_seen {
                // No stream collection was ever announced (not decodable media).
                return Ok(());
            }
            // Fail fast when the data holds no stream at all (not MPEG-TS, empty).
            let limit = if ctl.branches.load(Ordering::Acquire) == 0 {
                job.stall.min(NO_STREAM_TIMEOUT)
            } else {
                job.stall
            };
            if ctl.blocked.load(Ordering::Acquire) == 0
                && ctl.last_activity.lock().unwrap().elapsed() > limit
            {
                tracing::warn!(
                    expected = expected,
                    drained = ctl.branches_eos.load(Ordering::Acquire),
                    branches = ctl.branches.load(Ordering::Acquire),
                    eos_seen,
                    trace = ?trace.lock().unwrap(),
                    "decoder stalled"
                );
                return Err(if limit == NO_STREAM_TIMEOUT {
                    "no media stream found in segment".into()
                } else {
                    "decoder made no progress".into()
                });
            }
        }
    })();
    let _ = pipeline.set_state(gst::State::Null);

    result?;
    if let Some(f) = ctl.fatal() {
        return Err(f);
    }
    let vf = v.lock().unwrap().seg_frames;
    let af = a.lock().unwrap().seg_samples;
    if vf == 0 && af == 0 {
        let dropped = (
            ctl.decoded_frames.load(Ordering::Acquire),
            ctl.decoded_samples.load(Ordering::Acquire),
        );
        return Err(undelivered_reason(
            raw.video_min.or(raw.audio_min),
            seg.start_ns,
            ts_offset,
            dropped,
        ));
    }
    if vf == 0 || af == 0 {
        tracing::warn!(
            object_id = %seg.object_id,
            video_frames = vf,
            audio_samples = af,
            expected_streams = ctl.expected.load(Ordering::Acquire),
            drained_streams = ctl.branches_eos.load(Ordering::Acquire),
            trace = ?trace.lock().unwrap(),
            "segment decoded without video or without audio; the missing part is filled"
        );
    }
    Ok(())
}

fn add_video_branch(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    fmt: ProgramFormat,
    (ts_offset, raw_min): (i64, Option<i64>),
    range: Option<(i64, i64)>,
    out: Arc<Mutex<VideoOut>>,
    ctl: Arc<Ctl>,
) -> Result<(), String> {
    let conv = mk("videoconvert")?;
    let caps = mk("capsfilter")?;
    caps.set_property(
        "caps",
        gst::Caps::builder("video/x-raw")
            .field("format", "I420")
            .build(),
    );
    let sink = gst_app::AppSink::builder().sync(false).build();
    let frame_ns = fmt.frame_duration().nseconds() as i64;
    let mut checked = false;
    let mut last_ts: Option<i64> = None;
    let mut delta: Option<i64> = None;
    let label = out.lock().unwrap().label.clone();
    let ctl_cb = ctl.clone();
    let ctl_eos = ctl.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .eos(move |_| {
                ctl_eos.branches_eos.fetch_add(1, Ordering::AcqRel);
            })
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if !checked {
                    checked = true;
                    if let Some(msg) = sample
                        .caps()
                        .and_then(|c| check_caps(c, SinkCheck::Video(fmt)))
                    {
                        let msg = format!(
                            "format mismatch for {label}: {msg} (no scaling/rate conversion is performed)"
                        );
                        tracing::error!("{msg}");
                        ctl_cb.set_fatal(msg);
                        return Err(gst::FlowError::Error);
                    }
                }
                let Some(buf) = sample.buffer_owned() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                ctl_cb.decoded_frames.fetch_add(1, Ordering::AcqRel);
                let mut pts = buf.pts().map(|p| p.nseconds() as i64);
                if let (Some(p), Some(raw)) = (pts, raw_min) {
                    // First (lowest) frame defines the shift to container time.
                    pts = Some(p + *delta.get_or_insert(raw - p));
                }
                if let (Some(p), Some((r0, r1))) = (pts, range) {
                    if p + TOL_NS < r0 || p + TOL_NS >= r1 {
                        return Ok(gst::FlowSuccess::Ok);
                    }
                }
                let ts = match pts {
                    Some(p) => p + ts_offset,
                    None => last_ts.map_or(0, |t| t + frame_ns),
                };
                last_ts = Some(ts);
                let _g = BlockedGuard::new(&ctl_cb);
                if out.lock().unwrap().on_frame(ts, buf) {
                    Ok(gst::FlowSuccess::Ok)
                } else {
                    Err(gst::FlowError::Flushing)
                }
            })
            .build(),
    );
    link_branch(&ctl, pipeline, pad, &[&conv, &caps, sink.upcast_ref()])
}

fn add_audio_branch(
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    fmt: ProgramFormat,
    (ts_offset, raw_min): (i64, Option<i64>),
    range: Option<(i64, i64)>,
    out: Arc<Mutex<AudioOut>>,
    ctl: Arc<Ctl>,
) -> Result<(), String> {
    let conv = mk("audioconvert")?;
    let caps = mk("capsfilter")?;
    caps.set_property(
        "caps",
        gst::Caps::builder("audio/x-raw")
            .field("format", "F32LE")
            .field("layout", "interleaved")
            .build(),
    );
    let sink = gst_app::AppSink::builder().sync(false).build();
    let mut checked = false;
    let mut delta: Option<i64> = None;
    let label = out.lock().unwrap().label.clone();
    let (tl, bps) = {
        let o = out.lock().unwrap();
        (o.tl, o.bytes_per_sample.max(1))
    };
    // Object range expressed as clip-relative sample limits.
    let limit = range.map(|(r0, r1)| (tl.sample_at(r0 + ts_offset), tl.sample_at(r1 + ts_offset)));
    let ctl_cb = ctl.clone();
    let ctl_eos = ctl.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .eos(move |_| {
                ctl_eos.branches_eos.fetch_add(1, Ordering::AcqRel);
            })
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if !checked {
                    checked = true;
                    if let Some(msg) = sample
                        .caps()
                        .and_then(|c| check_caps(c, SinkCheck::Audio(fmt)))
                    {
                        let msg = format!(
                            "format mismatch for {label}: {msg} (no scaling/rate conversion is performed)"
                        );
                        tracing::error!("{msg}");
                        ctl_cb.set_fatal(msg);
                        return Err(gst::FlowError::Error);
                    }
                }
                let Some(buf) = sample.buffer() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                let ts = buf.pts().map(|p| {
                    let p = p.nseconds() as i64;
                    let d = raw_min.map_or(0, |raw| *delta.get_or_insert(raw - p));
                    p + d + ts_offset
                });
                let Ok(map) = buf.map_readable() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                ctl_cb
                    .decoded_samples
                    .fetch_add((map.len() / bps) as u64, Ordering::AcqRel);
                let _g = BlockedGuard::new(&ctl_cb);
                if out.lock().unwrap().on_audio(ts, map.as_slice(), limit) {
                    Ok(gst::FlowSuccess::Ok)
                } else {
                    Err(gst::FlowError::Flushing)
                }
            })
            .build(),
    );
    link_branch(&ctl, pipeline, pad, &[&conv, &caps, sink.upcast_ref()])
}

fn link_branch(
    ctl: &Ctl,
    pipeline: &gst::Pipeline,
    pad: &gst::Pad,
    chain: &[&gst::Element],
) -> Result<(), String> {
    pipeline.add_many(chain).map_err(|e| e.to_string())?;
    ctl.branches.fetch_add(1, Ordering::AcqRel);
    gst::Element::link_many(chain).map_err(|e| e.to_string())?;
    for e in chain {
        e.sync_state_with_parent().map_err(|e| e.to_string())?;
    }
    let sinkpad = chain[0].static_pad("sink").ok_or("no sink pad")?;
    pad.link(&sinkpad).map_err(|e| format!("pad link: {e:?}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------------
// Live clips (M3b)
// ---------------------------------------------------------------------------------

/// Span of a live clip's timeline (it is open-ended; the scheduler cuts it).
const LIVE_SPAN_NS: i64 = 1_000_000_000_000_000;

#[derive(Clone, Copy)]
struct LiveAnchor {
    gen: u64,
    /// Program timeline time of the anchor frame.
    at_ns: i64,
    /// Flow time that plays at `at_ns`; flow time then runs 1:1 with the timeline.
    flow_ns: i64,
}

struct LiveState {
    anchor: Option<LiveAnchor>,
    segs: Vec<MediaSegment>,
    ended: bool,
}

struct LiveShared {
    state: Mutex<LiveState>,
    cv: std::sync::Condvar,
    stop: Arc<AtomicBool>,
    ctl: Arc<Ctl>,
    fmt: ProgramFormat,
    label: String,
}

/// Control handle of a live clip: the driver anchors it and feeds it segment windows, the decode
/// thread plays the segments at their flow time relative to the anchor, the engine drops frames
/// that are behind the playhead (starvation) and fills while the queues are empty.
#[derive(Clone)]
pub struct LiveFeed(Arc<LiveShared>);

impl LiveFeed {
    /// Timeline time `at_ns` plays flow time `flow_ns` (start, live-edge position or resync).
    pub fn set_anchor(&self, at_ns: i64, flow_ns: i64) {
        let mut st = self.0.state.lock().unwrap();
        let gen = st.anchor.map_or(1, |a| a.gen + 1);
        st.anchor = Some(LiveAnchor {
            gen,
            at_ns,
            flow_ns,
        });
        st.segs.retain(|s| s.end_ns > flow_ns);
        self.0.cv.notify_all();
    }

    /// `(generation, at_ns, flow_ns)` of the current anchor; the generation changes with every
    /// (re)anchor, the engine restarts its frame counting then.
    pub fn anchor(&self) -> Option<(u64, i64, i64)> {
        self.0
            .state
            .lock()
            .unwrap()
            .anchor
            .map(|a| (a.gen, a.at_ns, a.flow_ns))
    }

    /// Adds the segments of a resolved window (duplicates are ignored). A format mismatch with the
    /// program fails the clip. `window.ended`: no more segments will come.
    pub fn push_window(&self, w: &playout_core::ResolvedWindow) -> Result<(), String> {
        if let Err(e) = validate_flow_format(&self.0.label, &w.format, &self.0.fmt) {
            let msg = e.to_string();
            self.0.ctl.set_fatal(msg.clone());
            return Err(msg);
        }
        let mut st = self.0.state.lock().unwrap();
        for s in &w.segments {
            let known = st
                .segs
                .iter()
                .any(|k| k.object_id == s.object_id && k.start_ns == s.start_ns);
            if !known {
                st.segs.push(s.clone());
            }
        }
        st.segs.sort_by_key(|s| s.start_ns);
        st.ended |= w.ended;
        self.0.cv.notify_all();
        Ok(())
    }

    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::Release);
        self.0.cv.notify_all();
    }
}

/// Opens a live clip: no segment is needed yet. The clip is on air as soon as the engine starts it
/// (black and silence until frames arrive) and plays what [`LiveFeed`] receives.
pub fn open_live_clip(
    item_id: &str,
    ctx: &OpenCtx,
    cfg: &SegmentConfig,
    refresh: Option<UrlRefresh>,
) -> Result<ClipDecoder, ClipError> {
    let label = item_label(item_id);
    let fmt = ctx.format;
    gst::init().map_err(|e| ClipError::Decode {
        uri: label.clone(),
        msg: e.to_string(),
    })?;
    let vq = Arc::new(BoundedQueue::new(ctx.queues.video_frames(&fmt)));
    let aq = Arc::new(BoundedQueue::new(ctx.queues.audio_buffers));
    let error = Arc::new(Mutex::new(None::<String>));
    let stop = Arc::new(AtomicBool::new(false));
    let ctl = Arc::new(Ctl {
        stop: stop.clone(),
        error: error.clone(),
        blocked: AtomicI32::new(0),
        branches: AtomicI32::new(0),
        expected: AtomicI32::new(-1),
        branches_eos: AtomicI32::new(0),
        decoded_frames: AtomicU64::new(0),
        decoded_samples: AtomicU64::new(0),
        first_segment_done: AtomicBool::new(false),
        last_activity: Mutex::new(Instant::now()),
    });
    let tl = Timeline::new(&fmt, 0, 0, LIVE_SPAN_NS);
    let v = Arc::new(Mutex::new(VideoOut {
        tl,
        q: vq.clone(),
        black: fmt.black_frame(),
        next_k: 0,
        seg_frames: 0,
        aborted: false,
        status: ctx.status.clone(),
        label: label.clone(),
    }));
    let a = Arc::new(Mutex::new(AudioOut {
        tl,
        q: aq.clone(),
        bytes_per_sample: fmt.channels as usize * crate::format::AUDIO_BYTES_PER_SAMPLE,
        next_s: 0,
        seg_samples: 0,
        seen: false,
        aborted: false,
        status: ctx.status.clone(),
        label: label.clone(),
    }));
    let shared = Arc::new(LiveShared {
        state: Mutex::new(LiveState {
            anchor: None,
            segs: Vec::new(),
            ended: false,
        }),
        cv: std::sync::Condvar::new(),
        stop: stop.clone(),
        ctl: ctl.clone(),
        fmt,
        label: label.clone(),
    });
    {
        let (shared, v, a, ctl) = (shared.clone(), v.clone(), a.clone(), ctl.clone());
        let (vq, aq) = (vq.clone(), aq.clone());
        let http = cfg.http.clone();
        let status = ctx.status.clone();
        let stall = cfg.stall_timeout;
        let item_id = item_id.to_string();
        std::thread::Builder::new()
            .name("live-decode".into())
            .spawn(move || {
                live_loop(
                    &shared, &v, &a, &ctl, &vq, &aq, http, refresh, stall, &status, item_id,
                );
            })
            .map_err(|e| ClipError::Decode {
                uri: label.clone(),
                msg: e.to_string(),
            })?;
    }
    let spec = ClipSpec {
        uri: label.clone(),
        trim_start: None,
        duration: None,
    };
    let info = MediaInfo {
        video: Some(VideoInfo {
            width: fmt.width,
            height: fmt.height,
            fps_num: fmt.fps_num as i32,
            fps_den: fmt.fps_den as i32,
        }),
        audio: Some(AudioInfo {
            sample_rate: fmt.sample_rate,
            channels: fmt.channels,
        }),
        duration: None,
    };
    let feed = LiveFeed(shared);
    let mut dec = ClipDecoder::external(spec, info, Some(vq), Some(aq), error, {
        let feed = feed.clone();
        Box::new(move || feed.stop())
    });
    dec.live = Some(feed);
    Ok(dec)
}

#[allow(clippy::too_many_arguments)]
fn live_loop(
    shared: &Arc<LiveShared>,
    v: &Arc<Mutex<VideoOut>>,
    a: &Arc<Mutex<AudioOut>>,
    ctl: &Arc<Ctl>,
    vq: &Arc<BoundedQueue<gst::Buffer>>,
    aq: &Arc<BoundedQueue<gst::Buffer>>,
    http: HttpConfig,
    refresh: Option<UrlRefresh>,
    stall: Duration,
    status: &StatusHandle,
    item_id: String,
) {
    let fmt = shared.fmt;
    let label = shared.label.clone();
    let job = DecodeJob {
        segs: Vec::new(),
        fmt,
        stall,
        label: label.clone(),
        item_id: item_id.clone(),
    };
    // The blocking client lives on this plain thread.
    let fetcher = SegmentFetcher::new(http);
    let mut gen = 0u64;
    let mut done_to = i64::MIN;
    loop {
        if shared.stop.load(Ordering::Acquire) || ctl.fatal().is_some() {
            break;
        }
        // Wait for an anchor and the next segment that still matters.
        let (anchor, seg) = {
            let mut st = shared.state.lock().unwrap();
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(anc) = st.anchor {
                    if anc.gen != gen {
                        break (anc, None);
                    }
                    let floor = done_to.max(anc.flow_ns);
                    if let Some(i) = st.segs.iter().position(|s| s.end_ns > floor) {
                        let s = st.segs.remove(i);
                        break (anc, Some(s));
                    }
                }
                st = shared
                    .cv
                    .wait_timeout(st, Duration::from_millis(100))
                    .unwrap()
                    .0;
            }
        };
        if anchor.gen != gen {
            // (Re)anchored: restart the clip timeline at the anchor flow time.
            gen = anchor.gen;
            let tl = Timeline::new(
                &fmt,
                anchor.flow_ns,
                anchor.flow_ns,
                anchor.flow_ns.saturating_add(LIVE_SPAN_NS),
            );
            {
                let mut vo = v.lock().unwrap();
                vo.tl = tl;
                vo.next_k = 0;
                vo.aborted = false;
            }
            {
                let mut ao = a.lock().unwrap();
                ao.tl = tl;
                ao.next_s = 0;
                ao.aborted = false;
            }
            vq.clear();
            aq.clear();
            done_to = anchor.flow_ns;
            if let Some(s) = seg {
                // Put it back; the next round picks it up with the fresh timeline.
                shared.state.lock().unwrap().segs.insert(0, s);
            }
            continue;
        }
        let Some(seg) = seg else { continue };
        let bytes = match &fetcher {
            Ok(f) => {
                let (res, counts) = f.fetch(&seg, &shared.stop, refresh.as_ref());
                if counts.retries + counts.failovers > 0 {
                    status.update(|s| {
                        s.segment_retries += counts.retries;
                        s.url_failovers += counts.failovers;
                    });
                }
                res.map_err(|e| redact_text(&e.to_string()))
            }
            Err(e) => Err(format!("http client unavailable: {e}")),
        };
        let outcome = match bytes {
            Err(e) => Err(e),
            Ok(b) => decode_segment(&seg, b, &job, v, a, ctl),
        };
        if shared.stop.load(Ordering::Acquire) || ctl.fatal().is_some() {
            break;
        }
        // A re-anchor during the decode makes this segment obsolete.
        if shared
            .state
            .lock()
            .unwrap()
            .anchor
            .is_some_and(|x| x.gen != gen)
        {
            continue;
        }
        match outcome {
            Ok(()) => {
                let mut vo = v.lock().unwrap();
                let k_end = vo.tl.frames_before(seg.end_ns);
                vo.fill_to(k_end);
                drop(vo);
                let mut ao = a.lock().unwrap();
                let s_end = ao.tl.samples_before(seg.end_ns);
                let seen = ao.seen;
                ao.fill_to(s_end, seen);
            }
            Err(reason) => {
                let reason = redact_text(&reason);
                tracing::error!(clip = %label, object_id = %seg.object_id, error = %reason,
                    "live segment failed; filling its span with black and silence");
                let (k_end, s_end) = {
                    let vo = v.lock().unwrap();
                    (
                        vo.tl.frames_before(seg.end_ns),
                        vo.tl.samples_before(seg.end_ns),
                    )
                };
                v.lock().unwrap().fill_to(k_end);
                a.lock().unwrap().fill_to(s_end, true);
                status.update(|s| {
                    s.segments_failed += 1;
                    s.last_error = Some(format!("{label} segment {}: {reason}", seg.object_id));
                });
                status.push_event(
                    EventKind::SegmentFailed,
                    Some(item_id.clone()),
                    format!("segment {}: {reason}", seg.object_id),
                );
            }
        }
        done_to = done_to.max(seg.end_ns);
        ctl.first_segment_done.store(true, Ordering::Release);
    }
    // The queues are left open: when nothing more comes the engine fills until the scheduler cuts.
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tl(fps: &str, anchor_ms: i64, in_ms: i64, out_ms: i64) -> Timeline {
        let f: ProgramFormat = format!("1280x720@{fps}").parse().unwrap();
        Timeline::new(
            &f,
            anchor_ms * 1_000_000,
            in_ms * 1_000_000,
            out_ms * 1_000_000,
        )
    }

    #[test]
    fn aligned_window_has_exact_frame_count() {
        // 25 fps, anchor 10 s, in = anchor + 1 s, out = anchor + 3 s -> 50 frames.
        let t = tl("25", 10_000, 11_000, 13_000);
        assert_eq!(t.frames(), 50);
        assert_eq!(t.frame_of(11_000 * 1_000_000), 0);
        assert_eq!(t.frame_of(12_960 * 1_000_000), 49);
        assert_eq!(t.frame_of(13_000 * 1_000_000), 50);
        assert_eq!(t.frame_of(10_960 * 1_000_000), -1);
        assert_eq!(t.samples(), 96_000);
        assert_eq!(t.frames_before(12_000 * 1_000_000), 25);
        assert_eq!(t.frames_before(20_000 * 1_000_000), 50);
        assert_eq!(t.frames_before(0), 0);
    }

    #[test]
    fn unaligned_window_counts_grid_frames_inside() {
        // in = 1.010 s: first frame at 1.040 s, out = 2.000 s -> frames at 1.04 .. 1.96.
        let t = tl("25", 0, 1_010, 2_000);
        assert_eq!(t.frames(), 24);
        assert_eq!(t.frame_of(1_040 * 1_000_000), 0);
    }

    #[test]
    fn ntsc_grid_does_not_drift() {
        // 30000 frames of 30000/1001 fps are exactly 1001 s.
        let t = tl("30000/1001", 0, 0, 1_001_000);
        assert_eq!(t.frames(), 30_000);
        // 1 ns jitter in the timestamp does not move the frame.
        let ts = 1_001_000_000_000i64 / 30_000 * 7_001 + 1;
        assert_eq!(t.frame_of(ts), 7_001);
    }

    #[test]
    fn pts_unwrap_and_alignment_around_2_pow_33() {
        let mut u = PtsUnwrap::default();
        let w = 1i64 << 33;
        assert_eq!(u.push(w - 10), w - 10);
        assert_eq!(u.push(5), w + 5); // forward wrap
        assert_eq!(u.push(w - 3), w - 3); // B-frame reordered back across the wrap
        assert_eq!(u.push(8), w + 8);
        // An object after the wrap, flow still before: shifted by one wrap.
        let exp = PTS_WRAP_NS + 2_000_000_000;
        assert_eq!(align_pts_to_expected(2_000_000_000, exp), exp);
        // Already aligned, or not on the flow timeline at all: untouched.
        assert_eq!(align_pts_to_expected(exp, exp), exp);
        assert_eq!(
            align_pts_to_expected(1_400_000_000, 1_700_000_000_000_000_000),
            1_400_000_000
        );
        assert_eq!(
            align_pts_to_expected(3_000_000_000, 1_000_000_000),
            3_000_000_000
        );
    }

    fn mseg(start: i64, ts_offset: i64, range: Option<(i64, i64)>) -> MediaSegment {
        MediaSegment {
            object_id: "o".into(),
            urls: vec![],
            start_ns: start,
            end_ns: start + 2 * S,
            ts_offset_ns: ts_offset,
            object_range_ns: range,
        }
    }

    const S: i64 = 1_000_000_000;

    #[test]
    fn ts_offset_is_derived_only_when_missing_and_far_off() {
        let pts = |v: Option<i64>, a: Option<i64>| TsPts {
            video_min: v,
            audio_min: a,
        };
        let flow = 19_216 * S;
        // Recorder PTS base far from the flow position, ts_offset missing: derived from video.
        let raw = pts(Some(3_670 * S), Some(3_670 * S - 20_000_000));
        assert_eq!(
            effective_ts_offset(&mseg(flow, 0, None), raw),
            flow - 3_670 * S
        );
        // Audio only.
        let raw_a = pts(None, Some(3_670 * S));
        assert_eq!(
            effective_ts_offset(&mseg(flow, 0, None), raw_a),
            flow - 3_670 * S
        );
        // Explicit non-zero ts_offset is never overridden.
        assert_eq!(effective_ts_offset(&mseg(flow, 7, None), raw), 7);
        // An object range keeps today's behaviour.
        assert_eq!(effective_ts_offset(&mseg(flow, 0, Some((0, S))), raw), 0);
        // Within tolerance (segment duration, >= 1 s): as today.
        let near = pts(Some(flow + 1_500_000_000), None);
        assert_eq!(effective_ts_offset(&mseg(flow, 0, None), near), 0);
        let far = pts(Some(flow - 2_500_000_000), None);
        assert_eq!(
            effective_ts_offset(&mseg(flow, 0, None), far),
            2_500_000_000
        );
        // No PTS found at all.
        assert_eq!(
            effective_ts_offset(&mseg(flow, 0, None), pts(None, None)),
            0
        );
        // After the wrap alignment the PTS is on the flow timeline: nothing derived.
        let flow_w = PTS_WRAP_NS + 2 * S;
        let aligned = align_pts_to_expected(2 * S, flow_w);
        assert_eq!(
            effective_ts_offset(&mseg(flow_w, 0, None), pts(Some(aligned), None)),
            0
        );
    }

    #[test]
    fn undelivered_reason_names_the_timestamps() {
        assert_eq!(
            undelivered_reason(Some(S), 2 * S, 0, (0, 0)),
            "no decodable media in segment"
        );
        let r = undelivered_reason(Some(3_670 * S), 19_216 * S, -5 * S / 2, (50, 96_000));
        assert!(
            r.starts_with("decoded media lies outside the clip window"),
            "{r}"
        );
        assert!(r.contains("first PTS 3670.000s"), "{r}");
        assert!(r.contains("flow start 19216.000s"), "{r}");
        assert!(r.contains("ts_offset -2.500s"), "{r}");
        assert!(r.contains("50 video frames, 96000 audio samples"), "{r}");
        assert!(undelivered_reason(None, 0, 0, (0, 1)).contains("first PTS unknown"));
    }

    #[test]
    fn rounding_tolerance_keeps_boundary_frame() {
        // Frame timestamp 0.5 ms early (90 kHz rounding) still belongs to the window.
        let t = tl("25", 0, 40, 120);
        assert_eq!(t.frames(), 2);
    }
}
