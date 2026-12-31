//! The monitor's own pipeline and its control thread (M4.md D2-D4).
//!
//! One `gst::Pipeline` (own bus, own clock base) is built lazily on the first viewer:
//!
//! ```text
//! vtap appsrc -> clocksync -> videorate(drop-only) -> videoscale -> capsfilter -> x264enc -> h264parse -> tee_v
//! atap appsrc -> clocksync -> audioconvert -> audioresample -> opusenc -> tee_a
//! per viewer: tee_v -> queue(leaky) -> rtph264pay -> webrtcbin.sink_0 ; tee_a -> queue(leaky) -> rtpopuspay -> webrtcbin.sink_1
//! ```
//!
//! The payloaders are per viewer (not shared): the viewer's own payload type must be used (webrtcbin
//! does not remap, SPIKE-M4.md) and every viewer needs its own SSRC / sequence numbers.
//!
//! All topology changes run on the single actor thread. Slow GStreamer state changes (webrtcbin to
//! NULL) run on detached worker threads. Nothing here runs on a program thread.

use super::sdp::OfferInfo;
use super::tap::{TapShared, TapSrcs};
use super::*;
use crate::format::ProgramFormat;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_webrtc as gst_webrtc;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::Instant;

/// appsrc depth. The engine emits slots up to `lead` (<= 500 ms) ahead of real time and `clocksync`
/// holds them until due, so the queue must cover that lead. Video is bounded by time (issue #10: a
/// fixed 16 frames covered 640 ms at 25 fps but only 320 ms at 50 fps, so a 50 fps program dropped
/// monitor frames whenever the lead exceeded that); see [`video_max_buffers`].
const VIDEO_MAX_TIME: Duration = Duration::from_millis(640);
/// Audio chunks do not depend on the video format (21 ms chunks: ~24 cover the lead).
const AUDIO_MAX_BUFFERS: u64 = 64;

/// [`VIDEO_MAX_TIME`] in frames of the program format (25 fps: 16, 50 fps: 32), at least 2.
pub(crate) fn video_max_buffers(f: &ProgramFormat) -> u64 {
    let ns = VIDEO_MAX_TIME.as_nanos() as u64;
    (ns.saturating_mul(u64::from(f.fps_num)))
        .div_ceil(1_000_000_000 * u64::from(f.fps_den.max(1)))
        .max(2)
}
/// A teardown whose tee pads were not released by a blocking probe this soon is forced.
const DETACH_FORCE: Duration = Duration::from_millis(300);
const TICK: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Phase {
    Connecting,
    Connected,
    Disconnected,
}

pub(crate) struct SessState {
    pub phase: Phase,
    pub since: Instant,
    pub pair: Option<SelectedPair>,
    pub connected_once: bool,
}

pub(crate) struct ViewerGst {
    pub webrtc: gst::Element,
    /// Every element of the viewer (webrtcbin included), for teardown.
    pub elements: Vec<gst::Element>,
    pub tee_pads: Vec<(gst::Element, gst::Pad)>,
}

pub(crate) struct Session {
    pub id: SessionId,
    pub created: Instant,
    pub max_age: Option<Duration>,
    pub policy: IcePolicy,
    pub info: OfferInfo,
    pub st: Mutex<SessState>,
    pub gst: Mutex<Option<ViewerGst>>,
    /// The (pruned) remote description applied to webrtcbin.
    pub offer: Mutex<String>,
    /// `Closed` is emitted once.
    pub closing: AtomicBool,
    /// `Opened` was emitted (only then is `Closed` emitted).
    pub opened: AtomicBool,
    pub gate_open: Arc<AtomicBool>,
    /// Packets received from the viewer (RTCP feedback, DTLS) once connected: liveness for abrupt drops.
    pub rx: Arc<AtomicU64>,
    pub rx_seen: Mutex<(u64, Instant)>,
}

pub(crate) enum Cmd {
    Add {
        s: Arc<Session>,
        /// `stun://` / `turn://` URLs for webrtcbin (contain credentials: never logged).
        urls: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<(), MonitorError>>,
    },
    Teardown(Arc<Session>),
    IceState {
        id: SessionId,
        state: gst_webrtc::WebRTCICEConnectionState,
    },
    Wake,
    Shutdown,
}

struct ActorHandle {
    tx: Sender<Cmd>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// State shared by the handle, the actor thread and the webrtcbin callbacks.
pub(crate) struct Shared {
    pub cfg: MonitorConfig,
    pub format: ProgramFormat,
    pub tap: Arc<TapShared>,
    pub sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    pub events: tokio::sync::broadcast::Sender<MonitorEvent>,
    pub restarts: AtomicU64,
    /// Last closed sessions with their reason (ring of 16).
    pub closed: Mutex<std::collections::VecDeque<(SessionId, CloseReason, Duration, Instant)>>,
    pub loopback: bool,
    actor: Mutex<Option<ActorHandle>>,
}

impl Shared {
    pub(crate) fn new(cfg: MonitorConfig, format: ProgramFormat, tap: Arc<TapShared>) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            format,
            tap,
            sessions: Mutex::new(HashMap::new()),
            events: tokio::sync::broadcast::channel(64).0,
            restarts: AtomicU64::new(0),
            closed: Mutex::new(std::collections::VecDeque::new()),
            // Test hook: also gather a 127.0.0.1 host candidate (libnice skips loopback otherwise).
            loopback: std::env::var("WHEP_ICE_LOOPBACK")
                .map(|v| v == "1")
                .unwrap_or(false),
            actor: Mutex::new(None),
        })
    }

    pub(crate) fn emit(&self, ev: MonitorEvent) {
        let _ = self.events.send(ev);
    }

    /// Starts the actor thread on first use.
    pub(crate) fn ensure_actor(self: &Arc<Self>) -> Result<Sender<Cmd>, MonitorError> {
        let mut g = self.actor.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = g.as_ref() {
            return Ok(a.tx.clone());
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let sh = self.clone();
        let txc = tx.clone();
        let join = std::thread::Builder::new()
            .name("monitor".into())
            .spawn(move || Actor::new(sh, txc).run(rx))
            .map_err(|e| MonitorError::Internal(format!("cannot start monitor thread: {e}")))?;
        *g = Some(ActorHandle {
            tx: tx.clone(),
            join: Some(join),
        });
        Ok(tx)
    }

    pub(crate) fn send(&self, cmd: Cmd) {
        let g = self.actor.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = g.as_ref() {
            let _ = a.tx.send(cmd);
        }
    }

    /// Stops the actor (drop of the last handle). Joins the thread.
    pub(crate) fn shutdown(&self) {
        let h = self.actor.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut a) = h {
            let _ = a.tx.send(Cmd::Shutdown);
            if let Some(j) = a.join.take() {
                let _ = j.join();
            }
        }
    }

    /// Removes the session from the table and emits `Closed` (once). The caller then tears the
    /// viewer down (`Cmd::Teardown`, or directly on the actor thread).
    pub(crate) fn mark_closed(&self, id: &SessionId, reason: CloseReason) -> Option<Arc<Session>> {
        let s = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)?;
        if !s.closing.swap(true, Relaxed) && s.opened.load(Relaxed) {
            tracing::info!(
                session = %id,
                reason = reason.as_str(),
                age_s = s.created.elapsed().as_secs(),
                "monitor session closed"
            );
            {
                let mut c = self.closed.lock().unwrap_or_else(|e| e.into_inner());
                if c.len() >= 16 {
                    c.pop_front();
                }
                c.push_back((id.clone(), reason, s.created.elapsed(), Instant::now()));
            }
            self.emit(MonitorEvent::Closed {
                id: id.clone(),
                reason,
            });
        }
        Some(s)
    }

    pub(crate) fn close(&self, id: &SessionId, reason: CloseReason) -> bool {
        match self.mark_closed(id, reason) {
            Some(s) => {
                self.send(Cmd::Teardown(s));
                true
            }
            None => false,
        }
    }
}

struct Pipe {
    pipeline: gst::Pipeline,
    tee_v: gst::Element,
    tee_a: gst::Element,
    venc: gst::Element,
    bus: gst::Bus,
}

struct Pending {
    since: Instant,
    elements: Vec<gst::Element>,
    pads: Vec<(gst::Element, gst::Pad, Arc<AtomicBool>)>,
}

struct Actor {
    sh: Arc<Shared>,
    tx: Sender<Cmd>,
    pipe: Option<Pipe>,
    active: HashSet<SessionId>,
    pending: Vec<Pending>,
    retry_after: Option<Instant>,
    backoff: Duration,
    last_fail: Option<Instant>,
    had_failure: bool,
    last_dropped: (u64, u64),
    last_dropped_at: Instant,
    fault_crash_at: Option<Instant>,
    built_once: bool,
}

#[derive(Default, Clone, Copy)]
struct Fault {
    crash_after: Option<Duration>,
    stall: bool,
}

/// Fault injection for the isolation tests (M4.md W10 e): `PLAYOUT_MONITOR_FAULT=crash_after_s:N|stall`.
/// Honoured only in debug builds or with the `monitor-fault` feature, never in release images.
fn fault_from_env() -> Fault {
    if !cfg!(any(debug_assertions, feature = "monitor-fault")) {
        return Fault::default();
    }
    match std::env::var("PLAYOUT_MONITOR_FAULT") {
        Ok(v) if v == "stall" => Fault {
            stall: true,
            ..Default::default()
        },
        Ok(v) => match v
            .strip_prefix("crash_after_s:")
            .and_then(|n| n.parse::<f64>().ok())
        {
            Some(n) => Fault {
                crash_after: Some(Duration::from_secs_f64(n)),
                ..Default::default()
            },
            None => Fault::default(),
        },
        Err(_) => Fault::default(),
    }
}

fn internal(e: impl std::fmt::Display) -> MonitorError {
    MonitorError::Internal(e.to_string())
}

fn make(factory: &str, name: &str) -> Result<gst::Element, MonitorError> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .map_err(|e| MonitorError::Internal(format!("element {factory}: {e}")))
}

impl Actor {
    fn new(sh: Arc<Shared>, tx: Sender<Cmd>) -> Self {
        let min = sh.cfg.restart_backoff.0;
        Self {
            sh,
            tx,
            pipe: None,
            active: HashSet::new(),
            pending: Vec::new(),
            retry_after: None,
            backoff: min,
            last_fail: None,
            had_failure: false,
            last_dropped: (0, 0),
            last_dropped_at: Instant::now(),
            fault_crash_at: None,
            built_once: false,
        }
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Cmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(cmd) => {
                    let r =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.handle(cmd)));
                    if r.is_err() {
                        tracing::error!(
                            "monitor command panicked; restarting the monitor pipeline"
                        );
                        self.fail_pipeline("panic");
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.housekeeping()));
            if r.is_err() {
                tracing::error!("monitor housekeeping panicked; restarting the monitor pipeline");
                self.fail_pipeline("panic");
            }
        }
        self.cleanup();
    }

    fn cleanup(&mut self) {
        let ids: Vec<SessionId> = self
            .sh
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for id in ids {
            self.sh.mark_closed(&id, CloseReason::Shutdown);
        }
        self.sh.tap.on.store(false, Relaxed);
        if let Ok(mut w) = self.sh.tap.srcs.write() {
            *w = None;
        }
        if let Some(p) = self.pipe.take() {
            // NULL on a worker, waited for at most 3 s: a wedged element must not hang the drop.
            let (tx, rx) = std::sync::mpsc::channel();
            let _ = std::thread::Builder::new()
                .name("monitor-teardown".into())
                .spawn(move || {
                    let _ = p.pipeline.set_state(gst::State::Null);
                    let _ = tx.send(());
                });
            let _ = rx.recv_timeout(Duration::from_secs(3));
        }
        self.active.clear();
        self.pending.clear();
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Add { s, urls, reply } => {
                let r = self.add(&s, &urls);
                if r.is_err() {
                    // Never leave a half-built viewer behind.
                    self.sh.mark_closed(&s.id, CloseReason::PipelineError);
                }
                let _ = reply.send(r);
            }
            Cmd::Teardown(s) => self.teardown(&s),
            Cmd::IceState { id, state } => self.ice_state(&id, state),
            Cmd::Wake => {}
            Cmd::Shutdown => {}
        }
    }

    // ------------------------------------------------------------------ pipeline

    fn ensure_pipe(&mut self) -> Result<(), MonitorError> {
        if self.pipe.is_some() {
            return Ok(());
        }
        if let Some(t) = self.retry_after {
            if Instant::now() < t {
                return Err(MonitorError::NotReady);
            }
        }
        match self.build_pipe() {
            Ok(p) => {
                if let Some(d) = fault_from_env().crash_after {
                    // One-shot, first build only (the restart must come up healthy).
                    if !self.built_once {
                        self.fault_crash_at = Some(Instant::now() + d);
                    }
                }
                self.built_once = true;
                self.pipe = Some(p);
                self.retry_after = None;
                if self.had_failure {
                    self.had_failure = false;
                    self.sh.restarts.fetch_add(1, Relaxed);
                    self.sh.emit(MonitorEvent::PipelineRestarted);
                    tracing::info!("monitor pipeline restarted");
                }
                Ok(())
            }
            Err(e) => {
                tracing::warn!(error = %e, "monitor pipeline could not be built");
                self.note_failure();
                Err(MonitorError::NotReady)
            }
        }
    }

    fn note_failure(&mut self) {
        let (min, max) = self.sh.cfg.restart_backoff;
        let now = Instant::now();
        self.backoff = match self.last_fail {
            Some(t) if now.duration_since(t) < Duration::from_secs(30) => {
                (self.backoff * 2).min(max)
            }
            _ => min,
        };
        self.last_fail = Some(now);
        self.retry_after = Some(now + self.backoff);
        self.had_failure = true;
    }

    fn build_pipe(&self) -> Result<Pipe, MonitorError> {
        let cfg = &self.sh.cfg;
        let f = &self.sh.format;
        let (w, h) = cfg.video_size;
        let video_max_buffers = video_max_buffers(f);
        // drop-only: never above the program's rate.
        let (fn_, fd) = if (f.fps_num as u64) > (cfg.video_fps as u64) * (f.fps_den as u64) {
            (cfg.video_fps, 1)
        } else {
            (f.fps_num, f.fps_den)
        };
        let out_fps = (fn_ as f64 / fd.max(1) as f64).max(1.0);
        let keyint = ((out_fps * cfg.keyint_s.max(1) as f64).round() as u32).max(1);
        let desc = format!(
            "appsrc name=vtap is-live=true format=time do-timestamp=false block=false max-buffers={video_max_buffers} max-bytes=0 leaky-type=downstream \
             ! clocksync name=vsync ! videorate name=vrate drop-only=true ! videoscale name=vscale add-borders=true \
             ! capsfilter name=vcaps caps=video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1,framerate={fn_}/{fd} \
             ! x264enc name=venc tune=zerolatency speed-preset=ultrafast bframes=0 key-int-max={keyint} bitrate={kbps} vbv-buf-capacity=1000 threads=2 \
             ! capsfilter caps=video/x-h264,profile=constrained-baseline ! h264parse config-interval=-1 \
             ! capsfilter caps=video/x-h264,stream-format=byte-stream,alignment=au ! tee name=tee_v allow-not-linked=true \
             appsrc name=atap is-live=true format=time do-timestamp=false block=false max-buffers={AUDIO_MAX_BUFFERS} max-bytes=0 leaky-type=downstream \
             ! clocksync name=async ! audioconvert ! audioresample ! capsfilter caps=audio/x-raw,rate=48000,channels=2 \
             ! opusenc name=aenc bitrate={abps} frame-size=20 inband-fec=true ! tee name=tee_a allow-not-linked=true",
            kbps = cfg.video_kbps,
            abps = cfg.audio_kbps as u64 * 1000,
        );
        let pipeline = gst::parse::launch(&desc)
            .map_err(internal)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| MonitorError::Internal("not a pipeline".into()))?;
        let by = |n: &str| -> Result<gst::Element, MonitorError> {
            pipeline
                .by_name(n)
                .ok_or_else(|| MonitorError::Internal(format!("missing element {n}")))
        };
        let vtap = by("vtap")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| MonitorError::Internal("vtap".into()))?;
        let atap = by("atap")?
            .downcast::<gst_app::AppSrc>()
            .map_err(|_| MonitorError::Internal("atap".into()))?;
        vtap.set_caps(Some(&f.video_caps()));
        atap.set_caps(Some(&f.audio_caps()));
        let venc = by("venc")?;
        let tee_v = by("tee_v")?;
        let tee_a = by("tee_a")?;

        // One IDR per second at most, whoever asks (new viewer, PLI/FIR forwarded by webrtcbin).
        let last = Arc::new(Mutex::new(None::<Instant>));
        if let Some(pad) = venc.static_pad("src") {
            pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = &info.data {
                    let is_fku = ev
                        .structure()
                        .map(|s| s.name() == "GstForceKeyUnit")
                        .unwrap_or(false);
                    if is_fku {
                        let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                        let now = Instant::now();
                        if l.map(|t| now.duration_since(t) < Duration::from_secs(1))
                            .unwrap_or(false)
                        {
                            return gst::PadProbeReturn::Drop;
                        }
                        *l = Some(now);
                    }
                }
                gst::PadProbeReturn::Ok
            });
        }

        if fault_from_env().stall {
            // Fault injection: a probe that never lets data through (the tap must stay non-blocking).
            if let Some(pad) = by("vsync")?.static_pad("src") {
                pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, |_, _| {
                    gst::PadProbeReturn::Ok
                });
            }
            tracing::warn!("monitor fault injection: stall");
        }

        let clock = gst::SystemClock::obtain();
        let base = clock.time().unwrap_or(gst::ClockTime::ZERO);
        pipeline.use_clock(Some(&clock));
        pipeline.set_start_time(gst::ClockTime::NONE);
        pipeline.set_base_time(base);
        pipeline.set_state(gst::State::Playing).map_err(|e| {
            MonitorError::Internal(format!("monitor pipeline would not start: {e}"))
        })?;
        let bus = pipeline
            .bus()
            .ok_or_else(|| MonitorError::Internal("no bus".into()))?;
        if let Ok(mut w) = self.sh.tap.srcs.write() {
            *w = Some(TapSrcs {
                video: vtap,
                audio: atap,
                clock: clock.upcast(),
                base_time: base,
                video_max_buffers,
                audio_max_buffers: AUDIO_MAX_BUFFERS,
            });
        }
        Ok(Pipe {
            pipeline,
            tee_v,
            tee_a,
            venc,
            bus,
        })
    }

    /// Ask the shared encoder for an IDR (rate limited by the probe on its src pad).
    fn force_idr(&self) {
        if let Some(p) = &self.pipe {
            let ev = gst_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .build();
            if let Some(pad) = p.venc.static_pad("src") {
                let _ = pad.send_event(ev);
            }
        }
    }

    fn fail_pipeline(&mut self, why: &str) {
        tracing::error!(
            reason = why,
            "monitor pipeline failed; closing viewers and restarting with backoff"
        );
        let ids: Vec<SessionId> = self
            .sh
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect();
        for id in ids {
            self.sh.mark_closed(&id, CloseReason::PipelineError);
        }
        self.sh.tap.on.store(false, Relaxed);
        if let Ok(mut w) = self.sh.tap.srcs.write() {
            *w = None;
        }
        self.active.clear();
        self.pending.clear();
        if let Some(p) = self.pipe.take() {
            // NULL on a worker: a wedged element must not wedge the actor.
            let _ = std::thread::Builder::new()
                .name("monitor-teardown".into())
                .spawn(move || {
                    let _ = p.pipeline.set_state(gst::State::Null);
                });
        }
        self.fault_crash_at = None;
        self.note_failure();
    }

    // ------------------------------------------------------------------ viewers

    fn add(&mut self, s: &Arc<Session>, urls: &[String]) -> Result<(), MonitorError> {
        self.ensure_pipe()?;
        let Some(pipe) = self.pipe.as_ref() else {
            return Err(MonitorError::NotReady);
        };
        let v = build_viewer(&self.sh, pipe, s, urls, &self.tx)?;
        *s.gst.lock().unwrap_or_else(|e| e.into_inner()) = Some(v);
        let was_empty = self.active.is_empty();
        self.active.insert(s.id.clone());
        if was_empty {
            self.sh.tap.gen.fetch_add(1, Relaxed);
            self.sh.tap.on.store(true, Relaxed);
        } else {
            // Encoders are already running: give the new viewer an entry point.
            self.force_idr();
        }
        Ok(())
    }

    fn teardown(&mut self, s: &Arc<Session>) {
        self.active.remove(&s.id);
        if self.active.is_empty() {
            self.sh.tap.on.store(false, Relaxed);
        }
        let Some(v) = s.gst.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let mut pads = Vec::new();
        for (tee, pad) in v.tee_pads {
            let done = Arc::new(AtomicBool::new(false));
            let (d, t, tx) = (done.clone(), tee.clone(), self.tx.clone());
            // Block the tee pad so that nothing is in flight while we unlink (D4).
            pad.add_probe(gst::PadProbeType::BLOCK_DOWNSTREAM, move |pad, _| {
                if !d.swap(true, Relaxed) {
                    detach_pad(&t, pad);
                    let _ = tx.send(Cmd::Wake);
                }
                gst::PadProbeReturn::Remove
            });
            pads.push((tee, pad, done));
        }
        self.pending.push(Pending {
            since: Instant::now(),
            elements: v.elements,
            pads,
        });
        self.finish_pending(false);
    }

    /// Completes teardowns whose pads are released (or forces them after `DETACH_FORCE`).
    fn finish_pending(&mut self, force_all: bool) {
        let pipeline = self.pipe.as_ref().map(|p| p.pipeline.clone());
        let mut keep = Vec::new();
        for p in std::mem::take(&mut self.pending) {
            let all_done = p.pads.iter().all(|(_, _, d)| d.load(Relaxed));
            let overdue = force_all || p.since.elapsed() >= DETACH_FORCE;
            if !all_done && !overdue {
                keep.push(p);
                continue;
            }
            for (tee, pad, done) in &p.pads {
                if !done.swap(true, Relaxed) {
                    // No data flowed through the blocked pad: nothing can be in flight.
                    detach_pad(tee, pad);
                }
            }
            let pl = pipeline.clone();
            let els = p.elements;
            let _ = std::thread::Builder::new()
                .name("monitor-teardown".into())
                .spawn(move || {
                    // webrtcbin first (it is the first element of the list): its sink pads go flushing,
                    // which unblocks the streaming threads of the upstream payloaders/queues. Stopping
                    // upstream first deadlocks on their stream locks.
                    for e in els.iter() {
                        let _ = e.set_state(gst::State::Null);
                    }
                    if let Some(pl) = pl {
                        for e in &els {
                            let _ = pl.remove(e);
                        }
                    }
                });
        }
        self.pending = keep;
    }

    fn ice_state(&mut self, id: &SessionId, state: gst_webrtc::WebRTCICEConnectionState) {
        use gst_webrtc::WebRTCICEConnectionState as S;
        let Some(s) = self
            .sh
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
        else {
            return;
        };
        match state {
            S::Connected | S::Completed => {
                let first = {
                    let mut st = s.st.lock().unwrap_or_else(|e| e.into_inner());
                    st.phase = Phase::Connected;
                    st.since = Instant::now();
                    let first = !st.connected_once;
                    st.connected_once = true;
                    first
                };
                if first {
                    // DTLS is up now: the entry point must come after this moment.
                    self.force_idr();
                    *s.rx_seen.lock().unwrap_or_else(|e| e.into_inner()) =
                        (s.rx.load(Relaxed), Instant::now());
                    let webrtc = s
                        .gst
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .map(|v| v.webrtc.clone());
                    if let Some(w) = webrtc {
                        attach_rx_probe(&w, s.rx.clone());
                        fetch_pair(self.sh.clone(), s.clone(), w);
                    }
                }
            }
            S::Disconnected => {
                let mut st = s.st.lock().unwrap_or_else(|e| e.into_inner());
                if st.phase != Phase::Disconnected {
                    st.phase = Phase::Disconnected;
                    st.since = Instant::now();
                }
            }
            S::Failed => {
                if let Some(s) = self.sh.mark_closed(id, CloseReason::IceFailed) {
                    self.teardown(&s);
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------ periodic

    fn housekeeping(&mut self) {
        self.finish_pending(false);
        self.poll_bus();
        if let Some(t) = self.fault_crash_at {
            if Instant::now() >= t {
                self.fault_crash_at = None;
                if let Some(p) = &self.pipe {
                    tracing::warn!("monitor fault injection: crash");
                    let _ = p.bus.post(
                        gst::message::Error::builder(
                            gst::CoreError::Failed,
                            "injected monitor fault",
                        )
                        .src(&p.pipeline)
                        .build(),
                    );
                }
            }
        }
        // Timeouts.
        let now = Instant::now();
        let (connect_timeout, disconnected_timeout) = (
            self.sh.cfg.connect_timeout,
            self.sh.cfg.disconnected_timeout,
        );
        let sessions: Vec<Arc<Session>> = self
            .sh
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for s in sessions {
            let reason = {
                let st = s.st.lock().unwrap_or_else(|e| e.into_inner());
                if s.max_age
                    .map(|a| now.duration_since(s.created) >= a)
                    .unwrap_or(false)
                {
                    Some(CloseReason::CredentialExpiry)
                } else {
                    match st.phase {
                        Phase::Connecting if now.duration_since(s.created) >= connect_timeout => {
                            Some(CloseReason::ConnectTimeout)
                        }
                        Phase::Disconnected
                            if now.duration_since(st.since) >= disconnected_timeout =>
                        {
                            Some(CloseReason::Disconnected)
                        }
                        Phase::Connected => {
                            // ICE itself takes ~20 s to notice an abruptly gone viewer: also watch the
                            // inbound packets (a live viewer sends RTCP feedback continuously).
                            let n = s.rx.load(Relaxed);
                            let mut seen = s.rx_seen.lock().unwrap_or_else(|e| e.into_inner());
                            if n != seen.0 {
                                *seen = (n, now);
                                None
                            } else if now.duration_since(seen.1) >= disconnected_timeout {
                                Some(CloseReason::Disconnected)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                }
            };
            if let Some(r) = reason {
                if let Some(s) = self.sh.mark_closed(&s.id, r) {
                    self.teardown(&s);
                }
            } else if !s.gate_open.load(Relaxed)
                && s.st.lock().unwrap_or_else(|e| e.into_inner()).phase == Phase::Connected
            {
                self.force_idr();
            }
        }
        // Periodic drop report.
        if now.duration_since(self.last_dropped_at) >= Duration::from_secs(5) {
            self.last_dropped_at = now;
            let d = (
                self.sh.tap.dropped_video.load(Relaxed),
                self.sh.tap.dropped_audio.load(Relaxed),
            );
            if d != self.last_dropped {
                self.last_dropped = d;
                self.sh.emit(MonitorEvent::Dropped {
                    video: d.0,
                    audio: d.1,
                });
            }
        }
    }

    fn poll_bus(&mut self) {
        let Some(bus) = self.pipe.as_ref().map(|p| p.bus.clone()) else {
            return;
        };
        while let Some(msg) = bus.pop() {
            use gst::MessageView as M;
            match msg.view() {
                M::Error(e) => {
                    let path = msg
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_default();
                    // An error inside one viewer's elements only ends that viewer.
                    let viewer = {
                        let sessions = self.sh.sessions.lock().unwrap_or_else(|e| e.into_inner());
                        sessions
                            .keys()
                            .find(|id| path.contains(&format!("/{}-", viewer_prefix(id))))
                            .cloned()
                    };
                    tracing::warn!(src = %path, error = %e.error(), "monitor bus error");
                    match viewer {
                        Some(id) => {
                            if let Some(s) = self.sh.mark_closed(&id, CloseReason::IceFailed) {
                                self.teardown(&s);
                            }
                        }
                        None => {
                            self.fail_pipeline("bus error");
                            return;
                        }
                    }
                }
                M::Latency(_) => {
                    if let Some(p) = &self.pipe {
                        let _ = p.pipeline.recalculate_latency();
                    }
                }
                M::Warning(w) => tracing::debug!(error = %w.error(), "monitor bus warning"),
                _ => {}
            }
        }
    }
}

/// `true` for `turn://user:pass@127.0.0.1:port?...` style webrtcbin URLs (credentials never logged).
pub(super) fn url_host_is_loopback(u: &str) -> bool {
    let Some(rest) = u.split_once("://").map(|x| x.1) else {
        return false;
    };
    let hostport = rest.rsplit_once('@').map(|x| x.1).unwrap_or(rest);
    let hostport = hostport.split('?').next().unwrap_or("");
    let host = if let Some(h) = hostport.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        hostport.rsplit_once(':').map(|x| x.0).unwrap_or(hostport)
    };
    host == "localhost" || host == "::1" || host.starts_with("127.")
}

fn viewer_prefix(id: &SessionId) -> String {
    format!("v{}", &id.0[..id.0.len().min(8)])
}

/// Counts every packet the viewer's transport receives (nicesrc output).
fn attach_rx_probe(webrtc: &gst::Element, rx: Arc<AtomicU64>) {
    let Ok(bin) = webrtc.clone().downcast::<gst::Bin>() else {
        return;
    };
    for e in bin.iterate_recurse().into_iter().flatten() {
        if e.factory().map(|f| f.name() == "nicesrc").unwrap_or(false) {
            if let Some(pad) = e.static_pad("src") {
                let rx = rx.clone();
                pad.add_probe(
                    gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                    move |_, _| {
                        rx.fetch_add(1, Relaxed);
                        gst::PadProbeReturn::Ok
                    },
                );
            }
        }
    }
}

fn detach_pad(tee: &gst::Element, pad: &gst::Pad) {
    if let Some(peer) = pad.peer() {
        let _ = pad.unlink(&peer);
    }
    tee.release_request_pad(pad);
}

/// Builds the per-viewer elements, links them and attaches them to the tees (last, so that no data
/// reaches elements that are not running yet).
fn build_viewer(
    sh: &Arc<Shared>,
    pipe: &Pipe,
    s: &Arc<Session>,
    urls: &[String],
    tx: &Sender<Cmd>,
) -> Result<ViewerGst, MonitorError> {
    let pre = viewer_prefix(&s.id);
    let nm = |n: &str| format!("{pre}-{n}");
    let policy = match s.policy {
        IcePolicy::All => "all",
        IcePolicy::Relay => "relay",
    };
    let webrtc = gst::ElementFactory::make("webrtcbin")
        .name(nm("webrtc"))
        .property_from_str("bundle-policy", "max-bundle")
        .property_from_str("ice-transport-policy", policy)
        .build()
        .map_err(|e| MonitorError::Internal(format!("webrtcbin: {e}")))?;
    let mut stun_set = false;
    for u in urls {
        if u.starts_with("stun://") {
            if !stun_set {
                webrtc.set_property("stun-server", u.as_str());
                stun_set = true;
            }
        } else if !webrtc.emit_by_name::<bool>("add-turn-server", &[&u.as_str()]) {
            // Never log the URL: it carries credentials.
            return Err(MonitorError::Internal(
                "webrtcbin refused a turn server".into(),
            ));
        }
    }
    if s.policy == IcePolicy::Relay {
        // Block deployment (no UDP exposure): with a local address set, libnice does not enumerate
        // the host interfaces, so every candidate socket is bound to loopback only. Its TURN/TCP
        // connection is bound to that address too, hence the TURN URLs must be loopback (the
        // playout-server TLS/TCP shim). ice-udp/ice-tcp=false does not work: libnice then
        // does no TURN allocation / pairing (tested, SPIKE-M4.md).
        if urls.iter().all(|u| url_host_is_loopback(u)) {
            let ice: gst::glib::Object = webrtc.property("ice-agent");
            let _ = ice.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]);
        } else {
            tracing::warn!(
                "relay policy with a non-loopback TURN url: candidate sockets are bound on the host interfaces (route TURN through the loopback shim to avoid that)"
            );
        }
    }
    if sh.loopback && s.policy == IcePolicy::All {
        let ice: gst::glib::Object = webrtc.property("ice-agent");
        let _ = ice.emit_by_name::<bool>("add-local-ip-address", &[&"127.0.0.1"]);
    }

    let queue = |n: &str| -> Result<gst::Element, MonitorError> {
        gst::ElementFactory::make("queue")
            .name(nm(n))
            .property_from_str("leaky", "downstream")
            .property("max-size-buffers", 0u32)
            .property("max-size-bytes", 0u32)
            .property("max-size-time", 200_000_000u64)
            .build()
            .map_err(internal)
    };
    let vq = queue("vq")?;
    let aq = queue("aq")?;
    let vpay = make("rtph264pay", &nm("vpay"))?;
    vpay.set_property("pt", s.info.video_pt as u32);
    vpay.set_property("config-interval", -1i32);
    let apay = make("rtpopuspay", &nm("apay"))?;
    apay.set_property("pt", s.info.audio_pt as u32);

    let elements = vec![
        webrtc.clone(),
        vq.clone(),
        vpay.clone(),
        aq.clone(),
        apay.clone(),
    ];
    pipe.pipeline.add_many(&elements).map_err(internal)?;

    let undo = |els: &[gst::Element]| {
        for e in els.iter() {
            let _ = e.set_state(gst::State::Null);
            let _ = pipe.pipeline.remove(e);
        }
    };
    let link = || -> Result<(Vec<(gst::Element, gst::Pad)>, ()), MonitorError> {
        let templ = webrtc
            .pad_template("sink_%u")
            .ok_or_else(|| MonitorError::Internal("webrtcbin without sink template".into()))?;
        let vcaps = gst::Caps::builder("application/x-rtp")
            .field("media", "video")
            .field("encoding-name", "H264")
            .field("clock-rate", 90000i32)
            .field("payload", s.info.video_pt as i32)
            .build();
        let acaps = gst::Caps::builder("application/x-rtp")
            .field("media", "audio")
            .field("encoding-name", "OPUS")
            .field("clock-rate", 48000i32)
            .field("encoding-params", "2")
            .field("payload", s.info.audio_pt as i32)
            .build();
        let vpad = webrtc
            .request_pad(&templ, None, Some(&vcaps))
            .ok_or_else(|| MonitorError::Internal("no webrtcbin video sink pad".into()))?;
        let apad = webrtc
            .request_pad(&templ, None, Some(&acaps))
            .ok_or_else(|| MonitorError::Internal("no webrtcbin audio sink pad".into()))?;
        gst::Element::link_many([&vq, &vpay]).map_err(internal)?;
        vpay.static_pad("src")
            .ok_or_else(|| MonitorError::Internal("rtph264pay src".into()))?
            .link(&vpad)
            .map_err(internal)?;
        gst::Element::link_many([&aq, &apay]).map_err(internal)?;
        apay.static_pad("src")
            .ok_or_else(|| MonitorError::Internal("rtpopuspay src".into()))?
            .link(&apad)
            .map_err(internal)?;
        Ok((Vec::new(), ()))
    };
    if let Err(e) = link() {
        undo(&elements);
        return Err(e);
    }

    // x264 constrained-baseline yields e.g. profile-level-id=42c016 (+ sprop-parameter-sets) in the
    // payloader caps; webrtcbin intersects the pad caps with the offer (42e01f), which would then
    // fail. Rewrite the caps event to the viewer's own value (QA finding, same fix as the mock).
    {
        let pli = s.info.profile_level_id.clone();
        if let Some(pad) = vpay.static_pad("src") {
            pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                if let Some(gst::PadProbeData::Event(ev)) = &info.data {
                    if let gst::EventView::Caps(c) = ev.view() {
                        let mut caps = c.caps_owned();
                        {
                            let caps = caps.make_mut();
                            if let Some(st) = caps.structure_mut(0) {
                                st.set("profile-level-id", pli.as_str());
                                st.remove_field("sprop-parameter-sets");
                            }
                        }
                        info.data = Some(gst::PadProbeData::Event(gst::event::Caps::new(&caps)));
                    }
                }
                gst::PadProbeReturn::Ok
            });
        }
    }

    // The viewer's first video buffer must be a key frame.
    let gate = s.gate_open.clone();
    if let Some(pad) = vq.static_pad("src") {
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if gate.load(Relaxed) {
                return gst::PadProbeReturn::Ok;
            }
            if let Some(gst::PadProbeData::Buffer(b)) = &info.data {
                if b.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                    return gst::PadProbeReturn::Drop;
                }
            }
            gate.store(true, Relaxed);
            gst::PadProbeReturn::Ok
        });
    }

    // ICE connection state -> actor.
    {
        let (tx, id) = (tx.clone(), s.id.clone());
        webrtc.connect_notify(Some("ice-connection-state"), move |b, _| {
            let state = b.property::<gst_webrtc::WebRTCICEConnectionState>("ice-connection-state");
            let _ = tx.send(Cmd::IceState {
                id: id.clone(),
                state,
            });
        });
    }

    for e in &elements {
        if e.sync_state_with_parent().is_err() {
            undo(&elements);
            return Err(MonitorError::Internal(
                "viewer elements would not start".into(),
            ));
        }
    }

    let mut tee_pads = Vec::new();
    for (tee, q) in [(&pipe.tee_v, &vq), (&pipe.tee_a, &aq)] {
        let attach = || -> Result<gst::Pad, MonitorError> {
            let tp = tee
                .request_pad_simple("src_%u")
                .ok_or_else(|| MonitorError::Internal("tee request pad".into()))?;
            let sink = q
                .static_pad("sink")
                .ok_or_else(|| MonitorError::Internal("queue sink".into()))?;
            if let Err(e) = tp.link(&sink) {
                tee.release_request_pad(&tp);
                return Err(internal(e));
            }
            Ok(tp)
        };
        match attach() {
            Ok(tp) => tee_pads.push((tee.clone(), tp)),
            Err(e) => {
                for (t, p) in &tee_pads {
                    detach_pad(t, p);
                }
                undo(&elements);
                return Err(e);
            }
        }
    }
    Ok(ViewerGst {
        webrtc,
        elements,
        tee_pads,
    })
}

/// Reads the selected candidate pair from `webrtcbin` stats and emits `Connected`.
fn fetch_pair(sh: Arc<Shared>, s: Arc<Session>, webrtc: gst::Element) {
    let promise = gst::Promise::with_change_func(move |reply| {
        let Ok(Some(stats)) = reply else {
            return;
        };
        let Some(pair) = parse_pair(stats) else {
            return;
        };
        s.st.lock().unwrap_or_else(|e| e.into_inner()).pair = Some(pair.clone());
        sh.emit(MonitorEvent::Connected {
            id: s.id.clone(),
            relay: pair.relay,
            local_type: pair.local_type,
            remote_type: pair.remote_type,
        });
    });
    webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);
}

pub(crate) fn parse_pair(stats: &gst::StructureRef) -> Option<SelectedPair> {
    let mut types: HashMap<String, String> = HashMap::new();
    let mut pairs: Vec<(String, String, String)> = Vec::new();
    let mut selected: Option<String> = None;
    for (name, v) in stats.iter() {
        let Ok(sub) = v.get::<gst::Structure>() else {
            continue;
        };
        if let Ok(t) = sub.get::<String>("candidate-type") {
            types.insert(name.to_string(), t);
        }
        if let (Ok(l), Ok(r)) = (
            sub.get::<String>("local-candidate-id"),
            sub.get::<String>("remote-candidate-id"),
        ) {
            pairs.push((name.to_string(), l, r));
        }
        if let Ok(sel) = sub.get::<String>("selected-candidate-pair-id") {
            selected = Some(sel);
        }
    }
    let pair = match &selected {
        Some(id) => pairs.iter().find(|(n, _, _)| n == id),
        None => None,
    }
    .or_else(|| pairs.first())?;
    let local = types
        .get(&pair.1)
        .cloned()
        .unwrap_or_else(|| "unknown".into());
    let remote = types
        .get(&pair.2)
        .cloned()
        .unwrap_or_else(|| "unknown".into());
    Some(SelectedPair {
        relay: local == "relay" || remote == "relay",
        local_type: local,
        remote_type: remote,
    })
}

#[cfg(test)]
mod queue_bound_tests {
    #[test]
    fn video_tap_bound_is_time() {
        let f = |s: &str| s.parse::<crate::format::ProgramFormat>().unwrap();
        assert_eq!(super::video_max_buffers(&f("1280x720@25")), 16);
        assert_eq!(super::video_max_buffers(&f("1920x1080@50")), 32);
        assert_eq!(super::video_max_buffers(&f("1920x1080@59.94")), 39);
        assert_eq!(super::video_max_buffers(&f("320x180@1")), 2);
    }
}
