//! The playout engine: feeds the persistent program pipeline from clip decoders.
//!
//! One thread, clock driven. Output slots (video frames at the program frame rate, audio
//! chunks of 1024 samples) are numbered; slot `n` gets PTS `n * frame_duration`. Each
//! slot is filled from the on-air clip when data is available, otherwise with black /
//! silence. Because every emitted slot takes the next position on the grid, timestamps
//! are strictly monotonic across clips, loop iterations, fills and output restarts; the
//! running offset of a clip is simply the grid position at which it began.
//!
//! Slots are emitted up to `lead` ahead of the pipeline clock, so an underflow decision is
//! taken close to real time. The next clip is opened on a worker thread (probe, validate,
//! preroll) before the current one ends, so transitions are gapless; a clip that is not
//! ready in time is covered with fill.
//!
//! A/V alignment at clip boundaries: a clip ends when its shorter stream ends; the longer
//! one is truncated at that point (like `-shortest`). A clip without audio plays silence
//! (and vice versa black), neither counted as fill.

use crate::clip::{ClipDecoder, ClipError, ClipSpec, QueueSizes};
use crate::format::{ProgramFormat, AUDIO_CHUNK_SAMPLES};
use crate::program::{InputDrops, ProgramConfig, ProgramPipeline, INPUT_MAX_TIME};
use crate::status::{CurrentItem, EventKind, PlayState, PlayoutStatus, StatusHandle};
use anyhow::Result;
use gstreamer as gst;
use playout_core::scte35::{CueDecision, SpliceKind};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Fill (black / silence) is only committed for slots at most this far ahead of the
/// clock, so a clip that is about to deliver is not pre-empted by fill.
/// Force an IDR on the first clip frame after an item start or a fill. Off: it breaks the strict
/// 2 s GOP grid (quality gate `video.gop`, tolerance 0) and `qp_min` already keeps that frame small.
/// SCTE-35 splice points (M3c) force an IDR explicitly through `ProgramPipeline::request_idr`.
const FORCE_IDR_AT_ITEM_START: bool = false;

/// Minimum video frames between two injected SCTE-35 sections.
const SCTE_MIN_FRAME_SPACING: u64 = 2;

/// Video queued at the program input beyond which the encoder counts as behind real time. A
/// healthy encoder takes frames as they arrive (the engine lead sits downstream of the encoder),
/// so this is well above normal jitter and below [`INPUT_MAX_TIME`], where drops start.
const INPUT_BACKLOG_WARN: gst::ClockTime =
    gst::ClockTime::from_nseconds(INPUT_MAX_TIME.nseconds() / 2);
const FILL_MARGIN: gst::ClockTime = gst::ClockTime::from_mseconds(100);

/// Everything a clip opener needs; handed to [`ClipOpen::open`] on the clip-open thread.
pub struct OpenCtx {
    pub format: ProgramFormat,
    pub queues: QueueSizes,
    /// For clip implementations that report fill / retries / failed segments.
    pub status: StatusHandle,
}

/// Deferred clip construction; runs on a worker thread so it may block (resolve, fetch,
/// pre-roll) without delaying the on-air clip.
pub type OpenFn = Box<dyn FnOnce(&OpenCtx) -> Result<ClipDecoder, ClipError> + Send>;

pub struct ClipOpen {
    /// Human readable label for logs / status (never a URL with credentials).
    pub label: String,
    pub item_id: Option<String>,
    /// Index in the playlist, if any.
    pub index: Option<usize>,
    pub open: OpenFn,
}

/// What a [`ClipSource`] hands to the engine.
pub enum NextClip {
    /// A file / URI clip opened with `uridecodebin3` (M1).
    Spec(ClipSpec),
    /// A clip built by the source itself (segment clips, lazily resolved playlist items).
    Open(ClipOpen),
}

impl From<ClipSpec> for NextClip {
    fn from(s: ClipSpec) -> Self {
        NextClip::Spec(s)
    }
}

/// Commands of the scheduler-driven mode ([`Playout::start_commanded`]). All times are
/// *timeline* nanoseconds: program running time plus the engine's timeline offset, which is
/// continuous across output restarts. The scheduler decides, the engine obeys on the frame grid.
pub enum EngineCmd {
    /// Open (resolve, fetch, pre-roll) the clip for slot `seq` on a worker thread.
    Preload { seq: u64, open: ClipOpen },
    /// Put slot `seq` on air at the frame at `at_ns`, cutting whatever is on air there. Until its
    /// clip is ready the program carries black and silence; it never stalls. A time that has
    /// already passed starts at the next free frame.
    StartAt { seq: u64, at_ns: i64 },
    /// End slot `seq` at the frame at `at_ns` (video and audio cut at the same position); fill follows
    /// until the next `StartAt`.
    EndAt { seq: u64, at_ns: i64 },
    /// Make sure the output timeline runs from `at_ns` on (fill when nothing is on air).
    Fill { at_ns: i64 },
    /// Drop the preload of slot `seq` (frees its decoder).
    Cancel { seq: u64 },
    /// No more items: finish (EOS) once nothing is on air or scheduled.
    Finish,
    /// Inject the SCTE-35 section of `cue` once the frame cursor reaches `cue.send_by_ns` (never
    /// earlier; at most one section per two frames). `splice_time` = output PTS of the frame at
    /// `cue.at_ns`.
    Cue { cue: CueDecision },
    /// Inject the cancel section for a cue sent earlier, once the cursor reaches `send_by_ns`.
    CueCancel {
        event_id: u32,
        kind: SpliceKind,
        send_by_ns: i64,
    },
    /// Force an IDR on the frame at `at_ns` (splice point, item start with cues). Must arrive before
    /// that frame is pushed to the encoder; a late request costs frames.
    ForceIdr { at_ns: i64 },
}

/// Feedback of the scheduler-driven engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    /// The preload of slot `seq` finished: `Ok(duration_ns)` = first data is buffered (play length of
    /// the clip when known), `Err` = it cannot be played.
    Prepared {
        seq: u64,
        result: Result<Option<i64>, String>,
    },
    /// Slot `seq` is on air; its first frame has timeline time `at_ns`.
    OnAir { seq: u64, at_ns: i64 },
    /// A SCTE-35 section went to the muxer. `cancel` = cancel section. `late`: the cue was derived
    /// with less than the minimum pre-roll left.
    CueSent {
        event_id: u32,
        item_id: Option<String>,
        at_ns: i64,
        cancel: bool,
        late: bool,
        /// `pts_time` written to the section (90 kHz), 0 for cancels.
        splice_pts_90k: u64,
    },
    /// A cue could not be sent (splice point already passed or SCTE-35 not configured).
    CueDropped {
        event_id: u32,
        item_id: Option<String>,
        at_ns: i64,
        reason: String,
    },
}

/// Receives [`EngineEvent`]s on the engine thread; must not block.
pub type EventSink = Arc<dyn Fn(EngineEvent) + Send + Sync>;

/// Timeline clock of a commanded engine: program running time plus a continuous offset.
#[derive(Clone)]
pub struct EngineClock {
    program: Arc<ProgramPipeline>,
    offset_ns: Arc<AtomicI64>,
}

impl EngineClock {
    /// Current timeline time in ns, `None` while the output is not running.
    pub fn now_ns(&self) -> Option<i64> {
        Some(
            self.program.running_time()?.nseconds() as i64 + self.offset_ns.load(Ordering::Acquire),
        )
    }
    /// Loudness control of the program this clock runs on.
    pub fn loudness(&self) -> crate::LoudnessHandle {
        self.program.loudness()
    }
    /// Timeline time minus program (PTS) time: `pts = timeline - offset`.
    pub fn offset_ns(&self) -> i64 {
        self.offset_ns.load(Ordering::Acquire)
    }
}

/// Connection of the scheduler driver to a commanded engine.
#[derive(Clone)]
pub struct EngineLink {
    pub(crate) tx: std::sync::mpsc::Sender<EngineCmd>,
    pub(crate) sink: Arc<Mutex<Option<EventSink>>>,
    pub(crate) clock: EngineClock,
    pub(crate) format: ProgramFormat,
}

impl EngineLink {
    /// Send a command; false when the engine has stopped.
    pub fn send(&self, cmd: EngineCmd) -> bool {
        self.tx.send(cmd).is_ok()
    }
    pub fn set_sink(&self, sink: EventSink) {
        *self.sink.lock().unwrap() = Some(sink);
    }
    pub fn clock(&self) -> &EngineClock {
        &self.clock
    }
    pub fn format(&self) -> ProgramFormat {
        self.format
    }
}

/// Supplies clips in play order. [`SingleFile`] (M1), [`crate::SegmentClip`] and
/// [`crate::SegmentClip`] implement it. `next_clip` must not block: anything slow
/// belongs in the returned [`ClipOpen`].
pub trait ClipSource: Send + 'static {
    /// Next clip to play, or None when the programme is over.
    fn next_clip(&mut self) -> Option<NextClip>;

    /// The engine opens the next clip at least this long before the current one ends
    /// (the larger of this and `PlayoutConfig::preload_lead` applies).
    fn preload_lead(&self) -> Option<Duration> {
        None
    }
}

/// One clip, optionally looping forever.
pub struct SingleFile {
    spec: ClipSpec,
    looping: bool,
    served: bool,
}

impl SingleFile {
    pub fn new(spec: ClipSpec, looping: bool) -> Self {
        Self {
            spec,
            looping,
            served: false,
        }
    }
}

impl ClipSource for SingleFile {
    fn next_clip(&mut self) -> Option<NextClip> {
        if self.served && !self.looping {
            return None;
        }
        self.served = true;
        Some(self.spec.clone().into())
    }
}

#[derive(Debug, Clone)]
pub struct PlayoutConfig {
    pub program: ProgramConfig,
    pub queues: QueueSizes,
    /// How far ahead of the pipeline clock output slots are emitted.
    pub lead: Duration,
    /// Start opening the next clip this long before the current one ends.
    pub preload_lead: Duration,
    /// Fill duration after a failed clip before the next one is attempted.
    pub failure_fill: Duration,
    /// A clip that has produced no data this long after becoming current is failed.
    pub clip_start_timeout: Duration,
    /// After the engine stops (status `Stopped`/`Finished`, EOS drained) park the engine thread
    /// instead of setting the pipeline to NULL. The owner must then end the process itself
    /// (`_exit`): tearing the pipeline down can abort the process in GLib's threaded resolver
    /// (srtsink cancelling its address lookup, observed on Debian trixie). Default false.
    pub park_on_stop: bool,
}

impl PlayoutConfig {
    pub fn new(program: ProgramConfig) -> Self {
        Self {
            program,
            queues: QueueSizes::default(),
            lead: Duration::from_millis(500),
            preload_lead: Duration::from_secs(5),
            failure_fill: Duration::from_secs(1),
            clip_start_timeout: Duration::from_secs(10),
            park_on_stop: false,
        }
    }
}

/// Handle to a running playout.
pub struct Playout {
    status: StatusHandle,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    link: Option<EngineLink>,
    monitor: crate::monitor::MonitorHandle,
}

impl Playout {
    /// Handle of the WHEP confidence monitor (M4); always valid, answers `Disabled` when turned off.
    pub fn monitor(&self) -> crate::monitor::MonitorHandle {
        self.monitor.clone()
    }

    pub fn start(cfg: PlayoutConfig, source: impl ClipSource) -> Result<Self> {
        Self::start_inner(cfg, Box::new(source), false)
    }

    /// Starts an engine that is driven by [`EngineCmd`]s (see [`crate::SchedulerDriver`]) instead
    /// of pulling clips from a [`ClipSource`]. The output stays up (fill) whatever the commands do.
    pub fn start_commanded(mut cfg: PlayoutConfig) -> Result<Self> {
        // Scheduler decisions precede the frame they concern by the driver lead (400 ms by default).
        cfg.lead = cfg.lead.min(Duration::from_millis(250));
        struct Never;
        impl ClipSource for Never {
            fn next_clip(&mut self) -> Option<NextClip> {
                None
            }
        }
        Self::start_inner(cfg, Box::new(Never), true)
    }

    /// The command link of a [`start_commanded`](Self::start_commanded) engine.
    pub fn link(&self) -> Option<EngineLink> {
        self.link.clone()
    }

    fn start_inner(
        cfg: PlayoutConfig,
        source: Box<dyn ClipSource>,
        commanded: bool,
    ) -> Result<Self> {
        gstreamer::init()?;
        let status = StatusHandle::default();
        let program = Arc::new(ProgramPipeline::new(&cfg.program, status.clone())?);
        let stop = Arc::new(AtomicBool::new(false));
        let mut link = None;
        let mut cm = None;
        if commanded {
            let (tx, rx) = std::sync::mpsc::channel();
            let sink: Arc<Mutex<Option<EventSink>>> = Default::default();
            let offset_ns = Arc::new(AtomicI64::new(0));
            link = Some(EngineLink {
                tx,
                sink: sink.clone(),
                clock: EngineClock {
                    program: program.clone(),
                    offset_ns: offset_ns.clone(),
                },
                format: cfg.program.format,
            });
            cm = Some(CmdMode {
                rx,
                sink,
                offset_ns,
                pre: BTreeMap::new(),
                ops: Vec::new(),
                cur_seq: None,
                tail: None,
                finish: false,
                scte: Vec::new(),
                last_scte_frame: 0,
            });
        }
        let monitor = program.monitor();
        let park_on_stop = cfg.park_on_stop;
        let mut engine = Engine::new(cfg, program.clone(), status.clone(), source, stop.clone());
        engine.cm = cm;
        program.start();
        let thread = std::thread::Builder::new()
            .name("playout-engine".into())
            .spawn(move || {
                // A panic in the engine must not vanish silently with the thread (issue #36):
                // log it and put it in the status; the rest of the exit path is unchanged.
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.run()));
                if let Err(e) = r {
                    let msg = format!("playout engine panicked: {}", panic_message(e.as_ref()));
                    tracing::error!("{msg}");
                    engine.status.update(|s| {
                        s.state = PlayState::Stopped;
                        s.last_error = Some(msg);
                    });
                }
                if park_on_stop {
                    // Never returns: the process is ended by its owner (see `park_on_stop`).
                    loop {
                        std::thread::park();
                    }
                }
                program.shutdown();
            })?;
        Ok(Self {
            status,
            stop,
            thread: Some(thread),
            link,
            monitor,
        })
    }

    /// Current broadcast status (item on air, position, fill counters).
    pub fn status(&self) -> PlayoutStatus {
        self.status.snapshot()
    }

    pub fn status_handle(&self) -> StatusHandle {
        self.status.clone()
    }

    /// True once the engine has stopped (source exhausted or `stop()` called).
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Requests a graceful stop: EOS is sent through the pipeline before shutdown.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    /// Blocks until the engine has finished; returns the final status.
    pub fn wait(mut self) -> PlayoutStatus {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.status.snapshot()
    }
}

impl Drop for Playout {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    /// Stream has data from the clip.
    Live,
    /// Clip has no such stream: play black / silence (not counted as fill).
    Silent,
    /// Stream finished; cursor position at which it ended.
    Done(gst::ClockTime),
}

/// Identity of a clip for logs and status.
#[derive(Clone)]
struct ClipMeta {
    label: String,
    item_id: Option<String>,
    index: Option<usize>,
}

struct Active {
    dec: ClipDecoder,
    meta: ClipMeta,
    v: St,
    a: St,
    a_buf: Vec<u8>,
    frames_out: u64,
    ready: bool,
    began: Instant,
    /// Live clips: anchor generation seen, frames / samples consumed (shown or dropped) since it.
    live_gen: u64,
    live_v_out: i64,
    live_a_out: i64,
}

enum Slot {
    /// No clip; waiting for the next one (or finished).
    None,
    /// Last clip failed; fill until the given program running time.
    Failed {
        until: gst::ClockTime,
    },
    Clip(Box<Active>),
}

struct Preload {
    handle: std::thread::JoinHandle<Result<ClipDecoder, ClipError>>,
    meta: ClipMeta,
}

struct Engine {
    cfg: PlayoutConfig,
    fmt: ProgramFormat,
    program: Arc<ProgramPipeline>,
    status: StatusHandle,
    source: Box<dyn ClipSource>,
    stop: Arc<AtomicBool>,

    preload_lead: Duration,
    cur: Slot,
    next: Option<Preload>,
    source_exhausted: bool,
    sequence: u64,

    started: bool,
    epoch: u64,
    v_n: u64,
    a_samples: u64,
    v_underflow: bool,
    /// The next clip video frame must be an IDR (item start / first frame after fill).
    want_idr: bool,
    /// The previous video frame pushed was fill or black.
    last_video_filler: bool,
    a_underflow: bool,
    last_backlog_warn: Option<Instant>,
    /// Last raw appsrc `dropped` counters seen (they restart from 0 if the element is reset).
    input_drops_seen: InputDrops,
    /// Total input drops (video + audio) at the last "behind real time" warning.
    drops_at_last_warn: u64,
    /// The input backlog/drop sampling panicked once and is switched off (issue #36): it is
    /// diagnostics only and must never take the engine, and with it the output, down.
    input_stats_disabled: bool,
    /// When the engine was created (idle-start grace in commanded mode).
    born: Instant,
    black: gst::Buffer,
    silence: gst::Buffer,
    /// Scheduler-driven mode state; `None` = pull mode (`ClipSource`).
    cm: Option<CmdMode>,
}

enum PreState {
    Opening(std::thread::JoinHandle<Result<ClipDecoder, ClipError>>),
    Ready(Box<ClipDecoder>),
}

struct PreSlot {
    meta: ClipMeta,
    state: PreState,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OpKind {
    /// Sorts before `Start` at the same time: the old slot ends where the new one begins.
    End,
    Start,
}

struct Op {
    at_ns: i64,
    kind: OpKind,
    seq: u64,
}

/// The outgoing clip: its audio keeps playing until the audio cursor reaches the cut.
struct Tail {
    active: Box<Active>,
    cut: gst::ClockTime,
}

/// Commanded mode: how long the engine waits for a first command before it starts the output
/// grid with fill on its own.
const IDLE_START_GRACE: Duration = Duration::from_secs(1);

struct CmdMode {
    rx: std::sync::mpsc::Receiver<EngineCmd>,
    sink: Arc<Mutex<Option<EventSink>>>,
    offset_ns: Arc<AtomicI64>,
    pre: BTreeMap<u64, PreSlot>,
    ops: Vec<Op>,
    cur_seq: Option<u64>,
    tail: Option<Tail>,
    finish: bool,
    /// SCTE-35 sections waiting for their send time, ordered by `send_by_ns`.
    scte: Vec<ScteJob>,
    /// Frame index of the last injected section (spacing).
    last_scte_frame: u64,
}

enum ScteJob {
    Cue(CueDecision),
    Cancel {
        event_id: u32,
        kind: SpliceKind,
        send_by_ns: i64,
    },
}

impl ScteJob {
    fn send_by_ns(&self) -> i64 {
        match self {
            ScteJob::Cue(c) => c.send_by_ns,
            ScteJob::Cancel { send_by_ns, .. } => *send_by_ns,
        }
    }
}

impl Engine {
    fn new(
        cfg: PlayoutConfig,
        program: Arc<ProgramPipeline>,
        status: StatusHandle,
        source: Box<dyn ClipSource>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let fmt = cfg.program.format;
        let preload_lead = cfg
            .preload_lead
            .max(source.preload_lead().unwrap_or_default());
        Self {
            preload_lead,
            fmt,
            black: fmt.black_frame(),
            silence: fmt.silence_chunk(),
            cfg,
            program,
            status,
            source,
            stop,
            cur: Slot::None,
            next: None,
            source_exhausted: false,
            sequence: 0,
            started: false,
            epoch: 0,
            v_n: 0,
            a_samples: 0,
            v_underflow: false,
            want_idr: true,
            last_video_filler: true,
            a_underflow: false,
            last_backlog_warn: None,
            input_drops_seen: InputDrops::default(),
            drops_at_last_warn: 0,
            input_stats_disabled: false,
            born: Instant::now(),
            cm: None,
        }
    }

    fn run(&mut self) {
        tracing::info!(format = %self.fmt, "playout engine started");
        let finished = loop {
            if self.stop.load(Ordering::Acquire) {
                tracing::info!("stop requested");
                break false;
            }
            self.housekeeping();
            if self.cm.is_some() {
                self.run_commanded_step();
                if self.started && self.is_finished_playing() {
                    break true;
                }
                if !self.started
                    && self
                        .cm
                        .as_ref()
                        .is_some_and(|c| c.finish && c.ops.is_empty())
                {
                    break true;
                }
            } else if let Some(now) = self.program.running_time() {
                if self.program.epoch() != self.epoch {
                    // Output (re)started: running time restarts at zero.
                    self.epoch = self.program.epoch();
                    self.started = false;
                }
                if !self.started {
                    self.check_ready();
                    if self.first_clip_resolved() {
                        self.init_cursors(now);
                    }
                }
                if self.started {
                    self.tick(now);
                    if self.is_finished_playing() {
                        break true;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Graceful end: EOS through encoders and muxer so the TS is complete.
        let drained = self.program.drain(self.cfg.lead + Duration::from_secs(5));
        if !drained {
            tracing::warn!("EOS did not reach the output sink before timeout");
        }
        self.cur = Slot::None;
        self.status.update(|s| {
            s.state = if finished {
                PlayState::Finished
            } else {
                PlayState::Stopped
            };
            s.current = None;
        });
        tracing::info!("playout engine stopped");
    }

    /// The first clip is decoding with data buffered (or has failed / there is none), so
    /// the timeline can start without opening with fill.
    fn first_clip_resolved(&self) -> bool {
        match &self.cur {
            Slot::Clip(c) => c.ready,
            Slot::Failed { .. } => true,
            Slot::None => self.source_exhausted,
        }
    }

    fn is_finished_playing(&self) -> bool {
        if let Some(cm) = &self.cm {
            return cm.finish
                && cm.ops.is_empty()
                && cm.tail.is_none()
                && !matches!(self.cur, Slot::Clip(_));
        }
        matches!(self.cur, Slot::None) && self.next.is_none() && self.source_exhausted
    }

    // ---- scheduler-driven mode ----------------------------------------------------

    fn emit_event(&self, ev: EngineEvent) {
        if let Some(cm) = &self.cm {
            let sink = cm.sink.lock().unwrap().clone();
            if let Some(f) = sink {
                f(ev);
            }
        }
    }

    fn offset(&self) -> i64 {
        self.cm
            .as_ref()
            .map_or(0, |c| c.offset_ns.load(Ordering::Acquire))
    }

    /// Video frame index of timeline time `ns` (nearest grid frame).
    fn frame_of(&self, ns: i64) -> i64 {
        let ns = (ns - self.offset()).max(0) as i128;
        let (num, den) = (self.fmt.fps_num as i128, self.fmt.fps_den as i128);
        ((2 * ns * num + den * 1_000_000_000) / (2 * den * 1_000_000_000)) as i64
    }

    /// Whether a fill slot may be held back until it is due (so a clip that is about to deliver can
    /// take it). In commanded mode with no clip on air and no item start due at this position, the
    /// slot is committed fill (hard-timed gap, take timeout, ...): emit it at once so the muxer
    /// keeps its full runway (otherwise the SRT output shows a ~150-200 ms read gap at the cut).
    fn fill_may_wait(&self, underflow: bool, pts: gst::ClockTime) -> bool {
        let Some(cm) = self.cm.as_ref() else {
            return true;
        };
        if underflow || cm.finish || matches!(self.cur, Slot::Clip(_)) {
            return true;
        }
        let at =
            pts.nseconds() as i64 + self.offset() + self.fmt.frame_duration().nseconds() as i64;
        cm.ops
            .iter()
            .any(|o| o.kind == OpKind::Start && o.at_ns <= at)
    }

    fn cursor_timeline_ns(&self) -> i64 {
        self.fmt.video_pts(self.v_n).nseconds() as i64 + self.offset()
    }

    /// One iteration of the commanded engine: commands, epoch handling, slot emission.
    fn run_commanded_step(&mut self) {
        self.process_cmds();
        let Some(now) = self.program.running_time() else {
            return;
        };
        if self.program.epoch() != self.epoch {
            // Output (re)started: running time restarts at zero. Keep the timeline continuous
            // by moving the offset, so scheduled times and pending cuts stay valid.
            let first = self.epoch == 0;
            self.epoch = self.program.epoch();
            if self.started && !first {
                let cm = self.cm.as_ref().unwrap();
                let old_cursor = self.fmt.video_pts(self.v_n).nseconds() as i64
                    + cm.offset_ns.load(Ordering::Acquire);
                cm.offset_ns
                    .store(old_cursor - now.nseconds() as i64, Ordering::Release);
                self.init_cursors(now);
                tracing::warn!("output restarted; timeline kept continuous");
            }
        }
        if !self.started
            && self.born.elapsed() >= IDLE_START_GRACE
            && self
                .cm
                .as_ref()
                .is_some_and(|c| c.pre.is_empty() && c.ops.is_empty())
        {
            // Nothing was scheduled (empty playlist, or the first item is still being resolved):
            // the output must still carry black, silence and PAT/PMT from the start rather
            // than stay mute until the first clip. The grid runs on; a later clip lands on it.
            tracing::info!(
                "no item scheduled yet; starting the program grid with black and silence"
            );
            self.init_cursors(now);
        }
        if self.started {
            self.tick(now);
        }
    }

    /// Starts the grid (once) at timeline time `at_ns`, or the next free frame if that has passed.
    fn ensure_started(&mut self, at_ns: i64) {
        if self.started {
            return;
        }
        let Some(now) = self.program.running_time() else {
            return;
        };
        let at = gst::ClockTime::from_nseconds((at_ns - self.offset()).max(0) as u64);
        self.init_cursors(now.max(at));
    }

    fn process_cmds(&mut self) {
        loop {
            let cmd = match self.cm.as_ref().unwrap().rx.try_recv() {
                Ok(c) => c,
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Driver gone: finish what is on air.
                    self.cm.as_mut().unwrap().finish = true;
                    break;
                }
            };
            match cmd {
                EngineCmd::Preload { seq, open } => {
                    let meta = ClipMeta {
                        label: open.label,
                        item_id: open.item_id,
                        index: open.index,
                    };
                    tracing::info!(clip = %meta.label, seq, "preloading clip");
                    let ctx = OpenCtx {
                        format: self.fmt,
                        queues: self.cfg.queues,
                        status: self.status.clone(),
                    };
                    let f = open.open;
                    match std::thread::Builder::new()
                        .name("clip-open".into())
                        .spawn(move || f(&ctx))
                    {
                        Ok(h) => {
                            self.cm.as_mut().unwrap().pre.insert(
                                seq,
                                PreSlot {
                                    meta,
                                    state: PreState::Opening(h),
                                },
                            );
                        }
                        Err(e) => self.emit_event(EngineEvent::Prepared {
                            seq,
                            result: Err(format!("cannot spawn clip-open thread: {e}")),
                        }),
                    }
                }
                EngineCmd::StartAt { seq, at_ns } => {
                    self.ensure_started(at_ns);
                    self.add_op(Op {
                        at_ns,
                        kind: OpKind::Start,
                        seq,
                    });
                }
                EngineCmd::EndAt { seq, at_ns } => self.add_op(Op {
                    at_ns,
                    kind: OpKind::End,
                    seq,
                }),
                EngineCmd::Fill { at_ns } => self.ensure_started(at_ns),
                EngineCmd::Cancel { seq } => {
                    let cm = self.cm.as_mut().unwrap();
                    cm.pre.remove(&seq);
                    cm.ops
                        .retain(|o| !(o.kind == OpKind::Start && o.seq == seq));
                }
                EngineCmd::Finish => self.cm.as_mut().unwrap().finish = true,
                EngineCmd::Cue { cue } => self.add_scte(ScteJob::Cue(cue)),
                EngineCmd::CueCancel {
                    event_id,
                    kind,
                    send_by_ns,
                } => self.add_scte(ScteJob::Cancel {
                    event_id,
                    kind,
                    send_by_ns,
                }),
                EngineCmd::ForceIdr { at_ns } => {
                    let pts = (at_ns - self.offset()).max(0) as u64;
                    let next = self.fmt.video_pts(self.v_n).nseconds();
                    if self.started && pts + 1 < next {
                        tracing::warn!(at_ns, "IDR requested for a frame that was already encoded");
                    }
                    self.program
                        .request_idr(Some(gst::ClockTime::from_nseconds(pts)));
                }
            }
        }
    }

    fn add_scte(&mut self, job: ScteJob) {
        let cm = self.cm.as_mut().unwrap();
        let at = job.send_by_ns();
        let i = cm.scte.partition_point(|j| j.send_by_ns() <= at);
        cm.scte.insert(i, job);
    }

    /// Called after each video frame is pushed: injects the next due SCTE-35 section (at most one per
    /// two frames, the muxer keeps one pending section per aggregate cycle).
    fn pump_scte(&mut self) {
        let cursor = self.cursor_timeline_ns();
        let frame = self.v_n;
        let Some(cm) = self.cm.as_mut() else {
            return;
        };
        if cm.scte.first().is_none_or(|j| j.send_by_ns() > cursor)
            || frame < cm.last_scte_frame + SCTE_MIN_FRAME_SPACING
        {
            return;
        }
        let job = cm.scte.remove(0);
        cm.last_scte_frame = frame;
        let offset = self.offset();
        let ev = match job {
            ScteJob::Cue(c) => {
                let pts = c.at_ns - offset;
                // The splice frame must still be ahead of the encoder (it is the PTS of an IDR).
                if pts < self.fmt.video_pts(frame).nseconds() as i64 {
                    EngineEvent::CueDropped {
                        event_id: c.event_id,
                        item_id: Some(c.item_id),
                        at_ns: c.at_ns,
                        reason: "splice point already passed".into(),
                    }
                } else {
                    let pts90 = (pts as u128 * 90_000 / 1_000_000_000) as u64 & ((1 << 33) - 1);
                    let bytes = playout_core::scte35::encode_section(&c, pts90, 0);
                    if self.program.inject_scte35(&bytes) {
                        EngineEvent::CueSent {
                            event_id: c.event_id,
                            item_id: Some(c.item_id),
                            at_ns: c.at_ns,
                            cancel: false,
                            late: c.late,
                            splice_pts_90k: pts90,
                        }
                    } else {
                        EngineEvent::CueDropped {
                            event_id: c.event_id,
                            item_id: Some(c.item_id),
                            at_ns: c.at_ns,
                            reason: "SCTE-35 output not configured or section rejected".into(),
                        }
                    }
                }
            }
            ScteJob::Cancel { event_id, kind, .. } => {
                let bytes = playout_core::scte35::encode_cancel_for(kind, event_id);
                if self.program.inject_scte35(&bytes) {
                    EngineEvent::CueSent {
                        event_id,
                        item_id: None,
                        at_ns: cursor,
                        cancel: true,
                        late: false,
                        splice_pts_90k: 0,
                    }
                } else {
                    EngineEvent::CueDropped {
                        event_id,
                        item_id: None,
                        at_ns: cursor,
                        reason: "SCTE-35 output not configured or section rejected".into(),
                    }
                }
            }
        };
        self.emit_event(ev);
    }

    fn add_op(&mut self, op: Op) {
        let cm = self.cm.as_mut().unwrap();
        // A repeated command (ItemEnded after CutTo) replaces the earlier one.
        cm.ops.retain(|o| !(o.kind == op.kind && o.seq == op.seq));
        cm.ops.push(op);
        cm.ops.sort_by_key(|o| (o.at_ns, o.kind));
    }

    /// Reaps finished preloads and reports them.
    fn poll_preloads(&mut self) {
        let done: Vec<u64> = self
            .cm
            .as_ref()
            .unwrap()
            .pre
            .iter()
            .filter(|(_, p)| matches!(&p.state, PreState::Opening(h) if h.is_finished()))
            .map(|(k, _)| *k)
            .collect();
        for seq in done {
            let slot = self.cm.as_mut().unwrap().pre.remove(&seq).unwrap();
            let PreState::Opening(h) = slot.state else {
                continue;
            };
            match h.join() {
                Ok(Ok(dec)) => {
                    let duration = dec.duration().map(|d| d.nseconds() as i64);
                    self.cm.as_mut().unwrap().pre.insert(
                        seq,
                        PreSlot {
                            meta: slot.meta,
                            state: PreState::Ready(Box::new(dec)),
                        },
                    );
                    self.emit_event(EngineEvent::Prepared {
                        seq,
                        result: Ok(duration),
                    });
                }
                Ok(Err(e)) => {
                    tracing::error!(clip = %slot.meta.label, error = %e, "clip could not be opened");
                    self.status.update(|s| {
                        s.items_skipped += 1;
                        s.last_error = Some(format!("{}: {e}", slot.meta.label));
                    });
                    self.status.push_event(
                        EventKind::ItemSkipped,
                        slot.meta.item_id.clone(),
                        e.to_string(),
                    );
                    self.emit_event(EngineEvent::Prepared {
                        seq,
                        result: Err(e.to_string()),
                    });
                }
                Err(_) => self.emit_event(EngineEvent::Prepared {
                    seq,
                    result: Err("clip open thread panicked".into()),
                }),
            }
        }
    }

    /// Moves the on-air clip to the tail: its video ends now, its audio at the same position.
    fn cut_current(&mut self) {
        let cut = self.fmt.video_pts(self.v_n);
        let old = std::mem::replace(&mut self.cur, Slot::None);
        let cm = self.cm.as_mut().unwrap();
        cm.cur_seq = None;
        if let Slot::Clip(active) = old {
            tracing::info!(clip = %active.meta.label, frames = active.frames_out, "clip cut");
            cm.tail = Some(Tail { active, cut });
            self.status.update(|s| {
                s.clips_completed += 1;
                s.current = None;
            });
        }
    }

    /// Applies the scheduled start/end operations that are due at the next video frame.
    fn apply_ops(&mut self) {
        loop {
            let Some(op) = self.cm.as_ref().unwrap().ops.first() else {
                return;
            };
            if self.frame_of(op.at_ns) > self.v_n as i64 {
                return;
            }
            let (kind, seq) = (op.kind, op.seq);
            match kind {
                OpKind::End => {
                    if self.cm.as_ref().unwrap().cur_seq == Some(seq) {
                        self.cut_current();
                    } else {
                        // Ended before it ever started (take timeout, truncation): drop it.
                        let cm = self.cm.as_mut().unwrap();
                        cm.ops
                            .retain(|o| !(o.kind == OpKind::Start && o.seq == seq));
                        cm.pre.remove(&seq);
                    }
                    let cm = self.cm.as_mut().unwrap();
                    if let Some(i) = cm
                        .ops
                        .iter()
                        .position(|o| o.kind == OpKind::End && o.seq == seq)
                    {
                        cm.ops.remove(i);
                    }
                }
                OpKind::Start => {
                    if self.cm.as_ref().unwrap().cur_seq == Some(seq) {
                        self.cm.as_mut().unwrap().ops.remove(0);
                        continue;
                    }
                    // The previous slot ends where this one begins, whether or not it is ready.
                    if self.cm.as_ref().unwrap().cur_seq.is_some() {
                        self.cut_current();
                    }
                    let state = self.cm.as_mut().unwrap().pre.remove(&seq);
                    match state {
                        Some(PreSlot {
                            meta,
                            state: PreState::Ready(dec),
                        }) => {
                            self.cm.as_mut().unwrap().ops.remove(0);
                            self.begin_clip(*dec, meta);
                            self.cm.as_mut().unwrap().cur_seq = Some(seq);
                            self.check_ready();
                            let at = self.cursor_timeline_ns();
                            self.emit_event(EngineEvent::OnAir { seq, at_ns: at });
                        }
                        Some(other) => {
                            // Still opening: fill (black/silence) until it is ready.
                            self.cm.as_mut().unwrap().pre.insert(seq, other);
                            return;
                        }
                        None => {
                            // Failed or cancelled: nothing to put on air.
                            self.cm.as_mut().unwrap().ops.remove(0);
                        }
                    }
                }
            }
        }
    }

    fn init_cursors(&mut self, now: gst::ClockTime) {
        let fd = self.fmt.frame_duration().nseconds().max(1);
        self.v_n = now.nseconds().div_ceil(fd);
        self.a_samples = (now.nseconds() * self.fmt.sample_rate as u64)
            .div_ceil(1_000_000_000 * AUDIO_CHUNK_SAMPLES)
            * AUDIO_CHUNK_SAMPLES;
        self.started = true;
    }

    // ---- clip lifecycle ---------------------------------------------------------

    fn housekeeping(&mut self) {
        // Surface decoder errors of the on-air clip.
        if let Slot::Clip(c) = &self.cur {
            if let Some(e) = c.dec.poll_error() {
                let meta = c.meta.clone();
                self.fail_clip(&meta, e, None, false);
            }
        }
        if self.cm.is_some() {
            self.poll_preloads();
        } else {
            self.adopt_next();
        }
        if let Slot::Failed { until } = self.cur {
            if self.program.running_time().is_some_and(|n| n >= until) {
                self.cur = Slot::None;
            }
        }
        // Start opening the next clip when due.
        if self.cm.is_none() && self.next.is_none() && !self.source_exhausted && self.preload_due()
        {
            match self.source.next_clip() {
                None => self.source_exhausted = true,
                Some(next) => {
                    let (meta, open): (ClipMeta, OpenFn) = match next {
                        NextClip::Spec(spec) => (
                            ClipMeta {
                                label: spec.uri.clone(),
                                item_id: None,
                                index: None,
                            },
                            Box::new(move |c: &OpenCtx| {
                                ClipDecoder::open(spec, &c.format, c.queues)
                            }),
                        ),
                        NextClip::Open(o) => (
                            ClipMeta {
                                label: o.label,
                                item_id: o.item_id,
                                index: o.index,
                            },
                            o.open,
                        ),
                    };
                    tracing::info!(clip = %meta.label, "preloading clip");
                    let ctx = OpenCtx {
                        format: self.fmt,
                        queues: self.cfg.queues,
                        status: self.status.clone(),
                    };
                    let handle = std::thread::Builder::new()
                        .name("clip-open".into())
                        .spawn(move || open(&ctx))
                        .expect("spawn clip-open");
                    self.next = Some(Preload { handle, meta });
                }
            }
        }
    }

    /// Takes a finished preload as the on-air clip when none is on air.
    fn adopt_next(&mut self) {
        if self.cm.is_some() || !matches!(self.cur, Slot::None) {
            return;
        }
        if self.next.as_ref().is_some_and(|p| p.handle.is_finished()) {
            let p = self.next.take().unwrap();
            match p.handle.join() {
                Ok(Ok(dec)) => self.begin_clip(dec, p.meta),
                Ok(Err(e)) => {
                    let (fallback, skipped) = match &e {
                        ClipError::Resolve { fallback, .. } => (Some(*fallback), true),
                        _ => (None, false),
                    };
                    self.fail_clip(&p.meta, e.to_string(), fallback, skipped);
                }
                Err(_) => {
                    self.fail_clip(&p.meta, "clip open thread panicked".into(), None, false);
                }
            }
        }
    }

    fn preload_due(&self) -> bool {
        match &self.cur {
            Slot::None | Slot::Failed { .. } => true,
            Slot::Clip(c) => {
                if c.dec.decode_finished() {
                    return true;
                }
                match c.dec.duration() {
                    Some(d) => {
                        let pos = self.fmt.video_pts(c.frames_out);
                        d.saturating_sub(pos)
                            <= gst::ClockTime::from_nseconds(self.preload_lead.as_nanos() as u64)
                    }
                    None => false,
                }
            }
        }
    }

    fn begin_clip(&mut self, dec: ClipDecoder, meta: ClipMeta) {
        self.sequence += 1;
        let sequence = self.sequence;
        tracing::info!(clip = %meta.label, sequence, "clip on air");
        self.want_idr = true;
        let v = if dec.video.is_some() {
            St::Live
        } else {
            St::Silent
        };
        let a = if dec.audio.is_some() {
            St::Live
        } else {
            St::Silent
        };
        let duration = dec.duration();
        let uri = meta.label.clone();
        let (item_id, playlist_index) = (meta.item_id.clone(), meta.index);
        self.program.loudness().mark_item_boundary();
        self.status.push_event(
            EventKind::ClipStarted,
            item_id.clone(),
            format!("{uri} on air"),
        );
        self.cur = Slot::Clip(Box::new(Active {
            dec,
            meta,
            v,
            a,
            a_buf: Vec::new(),
            frames_out: 0,
            ready: false,
            began: Instant::now(),
            live_gen: 0,
            live_v_out: 0,
            live_a_out: 0,
        }));
        self.status.update(|s| {
            s.clips_started += 1;
            s.current = Some(CurrentItem {
                uri,
                item_id,
                playlist_index,
                sequence,
                position: gst::ClockTime::ZERO,
                duration,
            });
        });
    }

    /// The clip cannot be played: cover its slot with black/silence for `fallback`
    /// (default `failure_fill`) on the program PTS grid, and carry on with the next one.
    fn fail_clip(
        &mut self,
        meta: &ClipMeta,
        err: String,
        fallback: Option<Duration>,
        skipped: bool,
    ) {
        let label = &meta.label;
        if skipped {
            tracing::error!(clip = %label, error = %err, "playlist item skipped; filling with black and silence");
        } else {
            tracing::error!(clip = %label, error = %err, "clip failed; filling with black and silence");
        }
        let fill = fallback.unwrap_or(self.cfg.failure_fill);
        // Measured from the next free slot of the grid, so the fill is a whole number of
        // frames starting exactly where the failed clip would have begun.
        let base = if self.started {
            self.fmt.video_pts(self.v_n)
        } else {
            self.program.running_time().unwrap_or_default()
        };
        let until = base + gst::ClockTime::from_nseconds(fill.as_nanos() as u64);
        self.cur = Slot::Failed { until };
        self.status.update(|s| {
            if skipped {
                s.items_skipped += 1;
            } else {
                s.clips_failed += 1;
            }
            s.last_error = Some(format!("{label}: {err}"));
            s.current = None;
        });
        if let Some(cm) = &mut self.cm {
            cm.cur_seq = None;
        }
        self.status.push_event(
            if skipped {
                EventKind::ItemSkipped
            } else {
                EventKind::ClipFailed
            },
            meta.item_id.clone(),
            err,
        );
    }

    fn complete_if_done(&mut self) {
        if let Slot::Clip(c) = &self.cur {
            if matches!(c.v, St::Done(_)) && matches!(c.a, St::Done(_)) {
                tracing::info!(uri = %c.dec.spec.uri, frames = c.frames_out, "clip completed");
                self.cur = Slot::None;
                if let Some(cm) = &mut self.cm {
                    cm.cur_seq = None;
                }
                self.status.update(|s| {
                    s.clips_completed += 1;
                    s.current = None;
                });
            }
        }
    }

    // ---- slot emission ----------------------------------------------------------

    /// Samples the program input queue: accumulates appsrc drops into the status and warns
    /// (rate-limited) when the encoder is behind real time.
    fn check_input_backlog(&mut self) {
        let backlog = self.program.video_backlog_time();
        let raw = self.program.input_drops();
        let delta = |cur: u64, seen: u64| if cur >= seen { cur - seen } else { cur };
        let dv = delta(raw.video_frames, self.input_drops_seen.video_frames);
        let da = delta(raw.audio_chunks, self.input_drops_seen.audio_chunks);
        self.input_drops_seen = raw;
        let mut total = 0;
        self.status.update(|s| {
            s.input_dropped_video_frames += dv;
            s.input_dropped_audio_chunks += da;
            s.input_backlog = backlog;
            total = s.input_dropped_video_frames + s.input_dropped_audio_chunks;
        });
        let dropped = total - self.drops_at_last_warn;
        if (backlog > INPUT_BACKLOG_WARN || dropped > 0)
            && self
                .last_backlog_warn
                .is_none_or(|t| t.elapsed() > Duration::from_secs(5))
        {
            self.last_backlog_warn = Some(Instant::now());
            self.drops_at_last_warn = total;
            tracing::warn!(
                backlog_ms = backlog.mseconds(),
                dropped_since_last_warning = dropped,
                "encoder is behind real time; program input backlog is growing"
            );
        }
    }

    fn tick(&mut self, now: gst::ClockTime) {
        let lead = gst::ClockTime::from_nseconds(self.cfg.lead.as_nanos() as u64);
        let horizon = now + lead;

        // Fell far behind (engine stall)? Resynchronise instead of bursting stale slots.
        if self.fmt.video_pts(self.v_n) + gst::ClockTime::from_seconds(2) < now {
            tracing::warn!("program timeline fell behind the clock; resynchronising");
            self.init_cursors(now);
        }
        if !self.input_stats_disabled {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.check_input_backlog()
            }));
            if let Err(e) = r {
                self.input_stats_disabled = true;
                let msg = format!(
                    "input backlog/drop sampling panicked ({}); disabled, output continues",
                    panic_message(e.as_ref())
                );
                tracing::error!("{msg}");
                self.status.update(|s| s.last_error = Some(msg));
            }
        }

        self.check_ready();
        while self.fmt.video_pts(self.v_n) <= horizon {
            if !self.emit_video(now) {
                break;
            }
            self.advance();
        }
        while self.fmt.audio_pts(self.a_samples) <= horizon {
            if !self.emit_audio(now) {
                break;
            }
            self.advance();
        }
        self.advance();

        let pos = self.fmt.video_pts(self.v_n);
        let (state, cur_pos) = match &self.cur {
            Slot::Clip(c) if c.ready => {
                (PlayState::Playing, Some(self.fmt.video_pts(c.frames_out)))
            }
            _ => (PlayState::Filling, None),
        };
        self.status.update(|s| {
            s.program_position = pos;
            s.state = state;
            if let (Some(p), Some(cur)) = (cur_pos, s.current.as_mut()) {
                cur.position = p;
            }
        });
    }

    /// Bookkeeping after a slot: clip completion, hand-over to the preloaded next clip.
    fn advance(&mut self) {
        if let Slot::Failed { until } = self.cur {
            if self.fmt.video_pts(self.v_n) >= until {
                self.cur = Slot::None;
            }
        }
        self.complete_if_done();
        self.adopt_next();
        self.check_ready();
    }

    /// A clip becomes ready once each of its streams has a buffer (or has ended).
    fn check_ready(&mut self) {
        let mut timed_out = None;
        if let Slot::Clip(c) = &mut self.cur {
            if !c.ready {
                // Start only once a little data is buffered, so the first burst of
                // slots (up to `lead`) cannot immediately underflow.
                let min_video = self.cfg.queues.video_frames(&self.fmt).min(20);
                let min_audio = self.cfg.queues.audio_buffers.min(30);
                let ok = |q: &Option<Arc<crate::queue::BoundedQueue<gst::Buffer>>>, min: usize| {
                    // A full queue cannot buffer more: waiting for `min` would deadlock the clip
                    // (e.g. few, large silence-fill buffers after a failed first segment).
                    q.as_ref()
                        .is_none_or(|q| q.len() >= min || q.is_closed() || q.is_full())
                };
                if c.dec.live.is_some()
                    || (ok(&c.dec.video, min_video) && ok(&c.dec.audio, min_audio))
                {
                    c.ready = true;
                } else if c.began.elapsed() > self.cfg.clip_start_timeout {
                    timed_out = Some(c.meta.clone());
                }
            }
        }
        if let Some(meta) = timed_out {
            self.fail_clip(&meta, "no data within start timeout".into(), None, false);
        }
    }

    /// Live clips: drops queued frames that are behind the playhead (the feed was starved, the
    /// frames arrived late) so the clip stays at its anchor position. Returns false when the clip has no
    /// anchor yet.
    fn live_sync_video(
        c: &mut Active,
        q: &Arc<crate::queue::BoundedQueue<gst::Buffer>>,
        tl_now: i64,
        fd: i64,
    ) -> bool {
        let Some((gen, at_ns, _)) = c.dec.live.as_ref().and_then(|l| l.anchor()) else {
            return false;
        };
        if c.live_gen != gen {
            c.live_gen = gen;
            c.live_v_out = 0;
            c.live_a_out = 0;
            c.a_buf.clear();
        }
        let expected = (tl_now - at_ns + fd / 2).div_euclid(fd.max(1));
        while c.live_v_out < expected {
            if q.pop().is_none() {
                break;
            }
            c.live_v_out += 1;
        }
        true
    }

    fn emit_video(&mut self, now: gst::ClockTime) -> bool {
        enum A {
            Data(gst::Buffer),
            Fill { underflow: bool },
            Black,
            Wait,
        }
        if self.cm.is_some() {
            self.apply_ops();
        }
        let cursor = self.fmt.video_pts(self.v_n);
        if self.is_finished_playing() {
            return false;
        }
        let live_tl_now = self.cursor_timeline_ns();
        let live_fd = self.fmt.frame_duration().nseconds() as i64;
        let action = match &mut self.cur {
            Slot::Clip(c) if c.ready => match c.v {
                St::Done(_) => A::Wait,
                St::Silent => match c.a {
                    St::Done(end) if cursor >= end => {
                        c.v = St::Done(cursor);
                        A::Wait
                    }
                    _ => A::Black,
                },
                St::Live => {
                    let q = c.dec.video.clone().unwrap();
                    if matches!(c.a, St::Done(end) if cursor >= end) {
                        // Audio ended first: truncate video here.
                        q.abort();
                        c.v = St::Done(cursor);
                        A::Wait
                    } else if c.dec.live.is_some()
                        && !Self::live_sync_video(c, &q, live_tl_now, live_fd)
                    {
                        // Live clip without an anchor yet, or only frames behind the playhead.
                        A::Fill { underflow: false }
                    } else if let Some(b) = q.pop() {
                        c.frames_out += 1;
                        c.live_v_out += 1;
                        self.v_underflow = false;
                        A::Data(b)
                    } else if q.is_drained() {
                        c.v = St::Done(cursor);
                        A::Wait
                    } else {
                        A::Fill { underflow: true }
                    }
                }
            },
            // Clip not ready yet, failed, or none: cover with fill.
            _ => A::Fill { underflow: false },
        };
        let pts = self.fmt.video_pts(self.v_n);
        let dur = self.fmt.frame_duration();
        if matches!(action, A::Fill { .. })
            && pts > now + FILL_MARGIN
            && self.fill_may_wait(matches!(action, A::Fill { underflow: true }), pts)
        {
            // Not due yet: give the clip a chance to deliver before committing to fill.
            return false;
        }
        let data_frame = matches!(action, A::Data(_));
        let (buf, filled) = match action {
            A::Wait => return false,
            A::Data(b) => (b, false),
            A::Black => (self.black.copy(), false),
            A::Fill { underflow } => {
                if underflow && !self.v_underflow {
                    tracing::warn!(position = %pts, "video underflow: inserting black");
                    self.status.update(|s| s.underflows += 1);
                }
                self.v_underflow = underflow;
                (self.black.copy(), true)
            }
        };
        let mut buf = buf;
        {
            let b = buf.make_mut();
            b.set_pts(pts);
            b.set_dts(gst::ClockTime::NONE);
            b.set_duration(dur);
        }
        if filled {
            self.status.update(|s| s.fill_video_frames += 1);
        }
        if FORCE_IDR_AT_ITEM_START && data_frame && (self.want_idr || self.last_video_filler) {
            self.program.request_idr(Some(pts));
            self.want_idr = false;
        }
        self.last_video_filler = !data_frame;
        if let Err(e) = self.program.push_video(buf) {
            tracing::warn!(pts = %pts, error = ?e, "video buffer rejected by the program pipeline");
        }
        self.v_n += 1;
        if self.cm.is_some() {
            self.pump_scte();
        }
        true
    }

    fn emit_audio(&mut self, now: gst::ClockTime) -> bool {
        enum A {
            Data(gst::Buffer),
            Fill { underflow: bool },
            Silent,
            Wait,
        }
        let chunk = self.fmt.audio_chunk_bytes();
        let cursor = self.fmt.audio_pts(self.a_samples);
        if self.is_finished_playing() {
            return false;
        }
        // The outgoing clip's audio plays until the audio cursor reaches the cut.
        let mut use_tail = false;
        if let Some(cm) = &mut self.cm {
            if let Some(t) = &cm.tail {
                if cursor >= t.cut {
                    cm.tail = None;
                } else {
                    use_tail = true;
                }
            }
        }
        let live_a_tl = self.fmt.audio_pts(self.a_samples).nseconds() as i64
            + self
                .cm
                .as_ref()
                .map_or(0, |c| c.offset_ns.load(Ordering::Acquire));
        let live_rate = self.fmt.sample_rate as i128;
        let live_bps = self.fmt.channels as usize * crate::format::AUDIO_BYTES_PER_SAMPLE;
        let src: Option<&mut Active> = if use_tail {
            self.cm
                .as_mut()
                .and_then(|c| c.tail.as_mut())
                .map(|t| &mut *t.active)
        } else {
            match &mut self.cur {
                Slot::Clip(c) if c.ready => Some(&mut **c),
                _ => None,
            }
        };
        let action = match src {
            Some(c) => match c.a {
                St::Done(_) if use_tail => A::Silent,
                St::Done(_) => A::Wait,
                St::Silent => match c.v {
                    St::Done(end) if cursor >= end => {
                        c.a = St::Done(cursor);
                        A::Wait
                    }
                    _ => A::Silent,
                },
                St::Live => {
                    let q = c.dec.audio.as_ref().unwrap();
                    if matches!(c.v, St::Done(end) if cursor >= end) {
                        q.abort();
                        c.a_buf.clear();
                        c.a = St::Done(cursor);
                        A::Wait
                    } else {
                        let live_expected = c.dec.live.as_ref().and_then(|l| {
                            l.anchor().map(|(gen, at_ns, _)| {
                                if c.live_gen != gen {
                                    c.live_gen = gen;
                                    c.live_v_out = 0;
                                    c.live_a_out = 0;
                                    c.a_buf.clear();
                                }
                                ((live_a_tl - at_ns).max(0) as i128 * live_rate / 1_000_000_000)
                                    as i64
                            })
                        });
                        let live_unanchored = c.dec.live.is_some() && live_expected.is_none();
                        while !live_unanchored && c.a_buf.len() < chunk {
                            let Some(b) = q.pop() else { break };
                            let mapped = b.map_readable();
                            if let Ok(m) = &mapped {
                                let n = (m.as_slice().len() / live_bps) as i64;
                                if let Some(exp) = live_expected {
                                    // Whole buffer behind the playhead: drop it.
                                    if c.a_buf.is_empty() && c.live_a_out + n <= exp {
                                        c.live_a_out += n;
                                        continue;
                                    }
                                    c.live_a_out += n;
                                }
                                c.a_buf.extend_from_slice(m.as_slice());
                            }
                        }
                        if c.a_buf.len() >= chunk {
                            self.a_underflow = false;
                            let rest = c.a_buf.split_off(chunk);
                            let data = std::mem::replace(&mut c.a_buf, rest);
                            A::Data(gst::Buffer::from_mut_slice(data))
                        } else if q.is_drained() {
                            if c.a_buf.is_empty() {
                                c.a = St::Done(cursor);
                                A::Wait
                            } else {
                                // Pad the tail to a whole chunk with silence.
                                let mut data = std::mem::take(&mut c.a_buf);
                                data.resize(chunk, 0);
                                A::Data(gst::Buffer::from_mut_slice(data))
                            }
                        } else {
                            A::Fill { underflow: true }
                        }
                    }
                }
            },
            None => A::Fill { underflow: false },
        };
        let action = match action {
            A::Fill { .. } if use_tail => A::Silent,
            a => a,
        };
        let pts = self.fmt.audio_pts(self.a_samples);
        let dur = self.fmt.audio_pts(AUDIO_CHUNK_SAMPLES);
        if matches!(action, A::Fill { .. })
            && pts > now + FILL_MARGIN
            && self.fill_may_wait(matches!(action, A::Fill { underflow: true }), pts)
        {
            return false;
        }
        let (buf, filled) = match action {
            A::Wait => return false,
            A::Data(b) => (b, false),
            A::Silent => (self.silence.copy(), false),
            A::Fill { underflow } => {
                if underflow && !self.a_underflow {
                    tracing::warn!(position = %pts, "audio underflow: inserting silence");
                    self.status.update(|s| s.underflows += 1);
                }
                self.a_underflow = underflow;
                (self.silence.copy(), true)
            }
        };
        let mut buf = buf;
        {
            let b = buf.make_mut();
            b.set_pts(pts);
            b.set_dts(gst::ClockTime::NONE);
            b.set_duration(dur);
        }
        if filled {
            self.status.update(|s| s.fill_audio_chunks += 1);
        }
        if let Err(e) = self.program.push_audio(buf) {
            tracing::warn!(pts = %pts, error = ?e, "audio buffer rejected by the program pipeline");
        }
        self.a_samples += AUDIO_CHUNK_SAMPLES;
        true
    }
}

/// Text of a caught panic payload (`&str` or `String`, as `panic!` produces).
fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".into())
}
