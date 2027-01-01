//! `SchedulerDriver`: runs the pure [`playout_core::scheduler::Scheduler`] against a commanded
//! [`Playout`] engine and exposes the control surface ([`PlayoutController`], contract C3).
//!
//! # Clock
//!
//! The driver owns the clock: scheduler time is the *timeline*, i.e. program running time plus the
//! engine's continuous offset, plus a small [`DriverConfig::lead`] so that every decision reaches the
//! engine before the frame it concerns is emitted (the engine itself runs a short lead ahead of the
//! pipeline clock). The driver thread sleeps until `Scheduler::next_wake_ns()` or until a command or
//! engine event arrives, so natural transitions are exact (the scheduler computes them from durations,
//! not from when ticks arrive) and take/cut latency is `lead` plus one frame.
//!
//! # Decisions
//!
//! * `Resolve` -> `EngineCmd::Preload` (resolve, fetch, pre-roll on a worker thread; result comes back
//!   as `Event::Resolved`).
//! * `ItemStarted` -> `StartAt`; `ItemEnded`/`CutTo`/`ItemTruncated` -> `EndAt` (frame-exact cut of video and
//!   audio at the same position); `ItemSkipped`/`CancelResolve` -> `Cancel`; `FillStarted` -> `Fill`;
//!   `PlaylistEnded`/`Stopped` -> `Finish`.
//! * Everything else is recorded as a status event (`GET /events`).
//!
//! The output never stops: a clip that is not ready is covered by black and silence by the engine, and
//! nothing here panics on scheduler or resolver input.

use crate::engine::{EngineCmd, EngineEvent, EngineLink, Playout};
use crate::http::UrlRefresh;
use crate::playlist::{ClipResolver, ResolveError};
use crate::segment::{item_label, open_clip_with, SegmentConfig};
use crate::ClipError;
use playout_core::control::{
    ControlError, ControlView, EditApplied, EditEffect, EffectKind, StatusEvent,
};
use playout_core::edit::{EditOp, EditRejection, EditRequest};
use playout_core::scheduler::{
    CutReason, Decision, Event, ResolveOutcome, Scheduler, SchedulerConfig, WindowOutcome,
};
use playout_core::{Playlist, PlaylistItem, Preflight, ResolvedClip};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

/// Driver tuning.
#[derive(Debug, Clone)]
pub struct DriverConfig {
    /// Give up resolving an item after this long.
    pub resolve_timeout: Duration,
    /// Segment fetch/decode settings of the clips the driver opens.
    pub segment: SegmentConfig,
    /// Scheduler time runs this far ahead of the timeline, so decisions precede the frame they concern.
    pub lead: Duration,
    /// Pre-flight timeout per item.
    pub preflight_timeout: Duration,
    /// Pre-flights in parallel per edit.
    pub preflight_parallel: usize,
    /// Capacity of the event ring (`GET /events`).
    pub event_capacity: usize,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            resolve_timeout: Duration::from_secs(30),
            segment: SegmentConfig::default(),
            lead: Duration::from_millis(400),
            preflight_timeout: Duration::from_secs(5),
            preflight_parallel: 8,
            event_capacity: 1000,
        }
    }
}

type PreflightFn = Arc<
    dyn Fn(PlaylistItem) -> Pin<Box<dyn Future<Output = Result<Preflight, ResolveError>> + Send>>
        + Send
        + Sync,
>;

type Reply = oneshot::Sender<Result<EditApplied, ControlError>>;
/// A control reply held back until the view it acknowledges is published.
type Ack = (Reply, Result<EditApplied, ControlError>);

#[allow(clippy::large_enum_variant)] // control requests are rare
enum Msg {
    Engine(EngineEvent),
    Edit {
        request: EditRequest,
        unverified: Vec<String>,
        reply: Reply,
    },
    Take {
        item_id: String,
        if_match: Option<u64>,
        reply: Reply,
    },
    Cut {
        if_match: Option<u64>,
        reply: Reply,
    },
    /// A live window request finished.
    Window {
        seq: u64,
        result: Result<playout_core::ResolvedWindow, String>,
    },
    Stop,
}

struct Shared {
    playlist: Arc<Playlist>,
    view: ControlView,
    events: VecDeque<StatusEvent>,
    next_event_id: u64,
    /// Every `(now_ns, Event)` fed to the scheduler (bounded), for replay of an incident.
    log: Vec<(i64, Event)>,
}

/// Entries kept in the replay log.
const LOG_CAP: usize = 200_000;

/// Control surface of the running driver (contract C3). `Send + Sync`, cheap to clone; no lock
/// is held across an await.
#[derive(Clone)]
pub struct PlayoutController {
    tx: Sender<Msg>,
    shared: Arc<Mutex<Shared>>,
    preflight: PreflightFn,
    clock: crate::engine::EngineClock,
    cfg: Arc<DriverConfig>,
}

/// Handle to the driver thread. Dropping it stops the driver (not the engine).
pub struct SchedulerDriver<R: ClipResolver> {
    stop: Arc<AtomicBool>,
    tx: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
    _resolver: std::marker::PhantomData<fn() -> R>,
}

impl<R: ClipResolver> SchedulerDriver<R> {
    /// Starts the driver for a commanded `playout` ([`Playout::start_commanded`]) with default tuning.
    pub fn start(
        playout: &Playout,
        sched_cfg: SchedulerConfig,
        playlist: Playlist,
        resolver: Arc<R>,
        rt: tokio::runtime::Handle,
    ) -> anyhow::Result<(Self, PlayoutController)> {
        Self::start_with(
            playout,
            sched_cfg,
            playlist,
            resolver,
            rt,
            DriverConfig::default(),
        )
    }

    pub fn start_with(
        playout: &Playout,
        sched_cfg: SchedulerConfig,
        playlist: Playlist,
        resolver: Arc<R>,
        rt: tokio::runtime::Handle,
        cfg: DriverConfig,
    ) -> anyhow::Result<(Self, PlayoutController)> {
        let link = playout
            .link()
            .ok_or_else(|| anyhow::anyhow!("playout was not started with start_commanded"))?;
        sched_cfg
            .validate()
            .map_err(|e| anyhow::anyhow!("invalid scheduler config: {e}"))?;
        if sched_cfg.allow_idle {
            playlist.validate_allow_empty()?;
        } else {
            playlist.validate()?;
        }
        let cfg = Arc::new(cfg);
        let (tx, rx) = channel::<Msg>();
        {
            let tx = tx.clone();
            link.set_sink(Arc::new(move |ev| {
                let _ = tx.send(Msg::Engine(ev));
            }));
        }
        let shared = Arc::new(Mutex::new(Shared {
            playlist: Arc::new(playlist.clone()),
            view: ControlView {
                revision: playlist.revision,
                on_air: None,
                next: vec![],
                frozen_until_ns: 0,
                now_ns: 0,
                timeline_origin_unix_ns: 0,
                live_head_lag_ns: None,
                pending_cues: vec![],
                taking: None,
            },
            events: VecDeque::new(),
            next_event_id: 1,
            log: Vec::new(),
        }));
        let flow = link.format().flow_format();
        let preflight = preflight_fn(resolver.clone(), flow);
        let controller = PlayoutController {
            tx: tx.clone(),
            shared: shared.clone(),
            preflight,
            clock: link.clock().clone(),
            cfg: cfg.clone(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mut d = Driver {
            link,
            resolver,
            rt,
            cfg,
            shared,
            sched: None,
            sched_cfg,
            playlist,
            pending: HashMap::new(),
            next_request: 1,
            expected_start: HashMap::new(),
            preloading: HashMap::new(),
            last_now: i64::MIN,
            origin_unix_ns: 0,
            ended: false,
            taking: None,
            taking_item: None,
            tx: tx.clone(),
            live_feeds: Default::default(),
        };
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("scheduler-driver".into())
            .spawn(move || d.run(rx, stop2))?;
        Ok((
            Self {
                stop,
                tx,
                thread: Some(thread),
                _resolver: std::marker::PhantomData,
            },
            controller,
        ))
    }

    /// Ends playback gracefully: the scheduler is stopped and the engine finishes (EOS).
    pub fn stop(&self) {
        let _ = self.tx.send(Msg::Stop);
    }

    /// True once the driver thread has exited.
    pub fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

impl<R: ClipResolver> Drop for SchedulerDriver<R> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------------

impl PlayoutController {
    /// Applies an edit (replace/insert/remove/replace_item/append, optionally with `take`).
    ///
    /// New or changed items are pre-flighted first (flow exists, format matches; max 8 in parallel,
    /// 5 s each); an unknown result (timeout, network, 5xx) never rejects, the item is listed in
    /// `unverified_items`. The revision is checked atomically by the scheduler at apply time.
    pub async fn edit(&self, req: EditRequest) -> Result<EditApplied, ControlError> {
        let current = self.playlist();
        let touched = touched_items(&current, &req.op);
        for it in &touched {
            if !it.tams.audio_flows.is_empty() {
                return Err(ControlError::Unsupported {
                    item_id: it.id.clone(),
                    feature: "audio_flows".into(),
                });
            }
        }
        let unverified = preflight_items(
            &self.preflight,
            touched,
            self.cfg.preflight_parallel,
            self.cfg.preflight_timeout,
        )
        .await?;
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Edit {
                request: req,
                unverified,
                reply,
            })
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }

    /// Puts `item_id` on air as soon as its first frame is ready.
    pub async fn take(
        &self,
        item_id: &str,
        if_match: Option<u64>,
    ) -> Result<EditApplied, ControlError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Take {
                item_id: item_id.to_string(),
                if_match,
                reply,
            })
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }

    /// Ends the on-air item now; the next item starts.
    pub async fn cut(&self, if_match: Option<u64>) -> Result<EditApplied, ControlError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Msg::Cut { if_match, reply })
            .map_err(|_| unavailable())?;
        rx.await.map_err(|_| unavailable())?
    }

    /// Current playlist snapshot (including its revision).
    /// Live loudness control of the program (ADR 0002); see [`crate::LoudnessHandle`].
    pub fn loudness_handle(&self) -> crate::LoudnessHandle {
        self.clock.loudness()
    }

    /// Effective loudness settings plus the latest measurement (`measured` also when off).
    pub fn loudness(&self) -> playout_core::loudness::LoudnessState {
        self.clock.loudness().state()
    }

    /// Validates and applies loudness settings live; returns the new state.
    pub fn set_loudness(
        &self,
        settings: playout_core::loudness::LoudnessSettings,
    ) -> Result<playout_core::loudness::LoudnessState, playout_core::loudness::LoudnessError> {
        self.clock.loudness().apply(settings)
    }

    pub fn playlist(&self) -> Arc<Playlist> {
        self.shared.lock().unwrap().playlist.clone()
    }

    /// Snapshot for `GET /status`.
    pub fn view(&self) -> ControlView {
        let mut v = self.shared.lock().unwrap().view.clone();
        if let Some(now) = self.clock.now_ns() {
            v.now_ns = now;
        }
        v
    }

    /// The `(now_ns, Event)` log fed to the scheduler so far (first 200 000 entries); with the
    /// scheduler config and the start playlist it reproduces every decision
    /// (`playout_core::scheduler::replay`).
    pub fn event_log(&self) -> Vec<(i64, Event)> {
        self.shared.lock().unwrap().log.clone()
    }

    /// Events with id greater than `id` (ring of 1000).
    pub fn events_since(&self, id: u64) -> Vec<StatusEvent> {
        self.shared
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| e.id > id)
            .cloned()
            .collect()
    }
}

fn preflight_fn<R: ClipResolver>(resolver: Arc<R>, flow: playout_core::FlowFormat) -> PreflightFn {
    Arc::new(move |item| {
        let (r, f) = (resolver.clone(), flow.clone());
        Box::pin(async move { r.preflight(&item, &f).await })
    })
}

/// Pre-flights `items` (at most `parallel` at a time, `timeout` each). Definite answers reject
/// (`item_gone`, `format_mismatch`, first problem in item order); unknown ones (timeout, network, token,
/// 5xx) never do and are returned as unverified item ids.
async fn preflight_items(
    f: &PreflightFn,
    items: Vec<PlaylistItem>,
    parallel: usize,
    timeout: Duration,
) -> Result<Vec<String>, ControlError> {
    if items.is_empty() {
        return Ok(vec![]);
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(parallel.max(1)));
    let mut set = tokio::task::JoinSet::new();
    for (i, item) in items.iter().cloned().enumerate() {
        let (f, sem) = (f.clone(), sem.clone());
        set.spawn(async move {
            let _permit = sem.acquire().await.ok();
            let r = tokio::time::timeout(timeout, f(item)).await;
            (i, r)
        });
    }
    let mut results: Vec<Option<Result<Result<Preflight, ResolveError>, ()>>> =
        (0..items.len()).map(|_| None).collect();
    while let Some(j) = set.join_next().await {
        if let Ok((i, r)) = j {
            results[i] = Some(r.map_err(|_| ()));
        }
    }
    let mut unverified = vec![];
    for (item, r) in items.iter().zip(results) {
        match r {
            Some(Ok(Ok(p))) => {
                if !p.format_ok {
                    return Err(ControlError::FormatMismatch {
                        item_id: item.id.clone(),
                        detail: "flow format differs from the program format".into(),
                    });
                }
                if !p.covers_timerange && p.segments_found == 0 && !item.tams.is_live() {
                    return Err(ControlError::ItemGone {
                        item_id: item.id.clone(),
                    });
                }
            }
            Some(Ok(Err(ResolveError::Gone(_)))) | Some(Ok(Err(ResolveError::NotFound(_)))) => {
                return Err(ControlError::ItemGone {
                    item_id: item.id.clone(),
                });
            }
            Some(Ok(Err(ResolveError::FormatMismatch(detail)))) => {
                return Err(ControlError::FormatMismatch {
                    item_id: item.id.clone(),
                    detail,
                });
            }
            _ => unverified.push(item.id.clone()),
        }
    }
    Ok(unverified)
}

fn unavailable() -> ControlError {
    ControlError::Unavailable("scheduler is not running".into())
}

/// Items an edit adds or changes (those that need a pre-flight).
fn touched_items(current: &Playlist, op: &EditOp) -> Vec<PlaylistItem> {
    match op {
        EditOp::Replace { playlist } => playlist
            .items
            .iter()
            .filter(|n| !current.items.iter().any(|o| o == *n))
            .cloned()
            .collect(),
        EditOp::Insert { items, .. } | EditOp::Append { items } => items.clone(),
        EditOp::ReplaceItem { item, .. } => vec![item.clone()],
        EditOp::Remove { .. } => vec![],
    }
}

// ---------------------------------------------------------------------------------
// Driver thread
// ---------------------------------------------------------------------------------

struct Pending {
    reply: Reply,
    unverified: Vec<String>,
}

struct Driver<R: ClipResolver> {
    link: EngineLink,
    resolver: Arc<R>,
    rt: tokio::runtime::Handle,
    cfg: Arc<DriverConfig>,
    shared: Arc<Mutex<Shared>>,
    sched: Option<Scheduler>,
    sched_cfg: SchedulerConfig,
    playlist: Playlist,
    pending: HashMap<u64, Pending>,
    next_request: u64,
    /// Scheduled start of slots that are not yet reported on air (for the measured error).
    expected_start: HashMap<u64, i64>,
    /// Item of each slot being pre-loaded (for the `item_ready` event).
    preloading: HashMap<u64, String>,
    last_now: i64,
    origin_unix_ns: i64,
    ended: bool,
    /// A cold take waiting for its first frame (best effort, for `/status`).
    taking: Option<playout_core::scheduler::SlotRef>,
    taking_item: Option<String>,
    tx: Sender<Msg>,
    /// Live clips by slot sequence, registered by their opener.
    live_feeds: LiveFeeds,
}

type LiveFeeds = Arc<Mutex<HashMap<u64, crate::segment::LiveFeed>>>;

fn unix_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

impl<R: ClipResolver> Driver<R> {
    /// Scheduler time: timeline now plus the lead, never going backwards.
    fn now(&mut self) -> Option<i64> {
        let t = self.link.clock().now_ns()? + self.cfg.lead.as_nanos() as i64;
        // Floor to the frame grid: every time the scheduler derives from the clock (first start of
        // the playlist, take instant) is then a frame boundary and items stay frame-exact.
        let (num, den) = self.sched_cfg.frame_rate;
        let k = (t as i128 * num as i128).div_euclid(den as i128 * 1_000_000_000);
        let t = playout_core::grid::frame_start_ns(k as i64, self.sched_cfg.frame_rate);
        self.last_now = self.last_now.max(t);
        Some(self.last_now)
    }

    fn run(&mut self, rx: Receiver<Msg>, stop: Arc<AtomicBool>) {
        // Wait for the output to run: the clock exists only then.
        let first = loop {
            if stop.load(Ordering::Acquire) {
                return;
            }
            if let Some(n) = self.now() {
                break n;
            }
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Msg::Engine(_)) | Err(RecvTimeoutError::Timeout) => {}
                Ok(m) => self.reject_early(m),
            }
        };
        // Timeline 0 in wall-clock terms (anchors hard-timed items): the timeline without the lead.
        self.origin_unix_ns = unix_ns() - (first - self.cfg.lead.as_nanos() as i64);
        let mut sc = self.sched_cfg;
        sc.timeline_origin_unix_ns = Some(self.origin_unix_ns);
        match Scheduler::new(self.playlist.clone(), sc) {
            Ok(s) => self.sched = Some(s),
            Err(e) => {
                tracing::error!(error = %e, "invalid playlist; scheduler not started");
                let _ = self.link.send(EngineCmd::Finish);
                return;
            }
        }
        self.dispatch(first, Event::Start { index: 0 });
        self.refresh_view(first);

        while !stop.load(Ordering::Acquire) {
            let now = self.now().unwrap_or(self.last_now);
            let wake = self.sched.as_ref().and_then(|s| s.next_wake_ns());
            let timeout = match wake {
                Some(w) if !self.ended => {
                    Duration::from_nanos((w - now).clamp(0, 250_000_000) as u64)
                        .max(Duration::from_millis(1))
                }
                _ => Duration::from_millis(250),
            };
            let mut stopping = false;
            let mut commanded = false;
            match rx.recv_timeout(timeout) {
                Ok(m) => {
                    commanded |= !matches!(m, Msg::Engine(_));
                    stopping |= self.on_msg(m)
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            while let Ok(m) = rx.try_recv() {
                commanded |= !matches!(m, Msg::Engine(_));
                stopping |= self.on_msg(m);
            }
            let now = self.now().unwrap_or(self.last_now);
            if !self.ended
                && (commanded
                    || self
                        .sched
                        .as_ref()
                        .and_then(|s| s.next_wake_ns())
                        .is_some_and(|w| w <= now))
            {
                self.dispatch(now, Event::Tick);
            }
            self.refresh_view(now);
            if stopping {
                break;
            }
        }
        tracing::info!("scheduler driver stopped");
    }

    /// Control requests that arrive before the scheduler runs.
    fn reject_early(&mut self, m: Msg) {
        let err = || Err(unavailable());
        match m {
            Msg::Edit { reply, .. } | Msg::Take { reply, .. } | Msg::Cut { reply, .. } => {
                let _ = reply.send(err());
            }
            _ => {}
        }
    }

    /// Handles one message; true = stop the driver.
    fn on_msg(&mut self, m: Msg) -> bool {
        let now = self.now().unwrap_or(self.last_now);
        match m {
            Msg::Stop => {
                self.dispatch(now, Event::Stop);
                return true;
            }
            Msg::Engine(EngineEvent::Prepared { seq, result }) => {
                let item = self.preloading.remove(&seq);
                let outcome = match result {
                    Ok(duration_ns) => {
                        self.push_event(
                            "item_ready",
                            now,
                            item,
                            serde_json::json!({ "seq": seq, "duration_ns": duration_ns }),
                        );
                        ResolveOutcome::Ready { duration_ns }
                    }
                    Err(reason) => ResolveOutcome::Failed { reason },
                };
                self.dispatch(now, Event::Resolved { seq, outcome });
            }
            Msg::Engine(EngineEvent::OnAir { seq, at_ns }) => {
                let expected = self.expected_start.remove(&seq);
                let mut detail = serde_json::json!({ "seq": seq });
                if let Some(e) = expected {
                    detail["error_ns"] = (at_ns - e).into();
                    detail["expected_ns"] = e.into();
                }
                self.push_event("on_air", at_ns, None, detail);
                self.dispatch(now, Event::OnAir { seq, at_ns });
            }
            Msg::Window { seq, result } => {
                let feed = self.live_feeds.lock().unwrap().get(&seq).cloned();
                let outcome = match result {
                    Ok(w) => match feed.as_ref().map_or(Ok(()), |f| f.push_window(&w)) {
                        Ok(()) => WindowOutcome::Ready(w),
                        Err(reason) => WindowOutcome::Failed { reason },
                    },
                    Err(reason) => WindowOutcome::Failed { reason },
                };
                self.dispatch(now, Event::WindowResolved { seq, outcome });
            }
            Msg::Engine(EngineEvent::CueSent {
                event_id,
                item_id,
                at_ns,
                cancel,
                late,
                splice_pts_90k,
            }) => {
                if cancel {
                    self.push_event(
                        "cue_cancel_sent",
                        at_ns,
                        None,
                        serde_json::json!({ "event_id": event_id }),
                    );
                } else {
                    self.push_event(
                        "cue_sent",
                        at_ns,
                        item_id,
                        serde_json::json!({
                            "event_id": event_id,
                            "late": late,
                            "splice_pts_90k": splice_pts_90k,
                            "sent_at_ns": now,
                        }),
                    );
                }
            }
            Msg::Engine(EngineEvent::CueDropped {
                event_id,
                item_id,
                at_ns,
                reason,
            }) => {
                tracing::warn!(event_id, %reason, "SCTE-35 cue dropped");
                self.push_event(
                    "cue_dropped",
                    at_ns,
                    item_id,
                    serde_json::json!({ "event_id": event_id, "reason": reason }),
                );
            }
            Msg::Edit {
                request,
                unverified,
                reply,
            } => {
                let id = self.new_request(reply, unverified);
                self.dispatch(
                    now,
                    Event::Edit {
                        request_id: id,
                        request,
                    },
                );
            }
            Msg::Take {
                item_id,
                if_match,
                reply,
            } => {
                let id = self.new_request(reply, vec![]);
                self.dispatch(
                    now,
                    Event::Take {
                        request_id: id,
                        item_id,
                        if_match,
                    },
                );
            }
            Msg::Cut { if_match, reply } => {
                let id = self.new_request(reply, vec![]);
                self.dispatch(
                    now,
                    Event::Cut {
                        request_id: id,
                        if_match,
                    },
                );
            }
        }
        false
    }

    fn new_request(&mut self, reply: Reply, unverified: Vec<String>) -> u64 {
        let id = self.next_request;
        self.next_request += 1;
        self.pending.insert(id, Pending { reply, unverified });
        id
    }

    /// Feeds one event to the scheduler and executes the resulting decisions.
    fn dispatch(&mut self, now: i64, ev: Event) {
        let Some(sched) = self.sched.as_mut() else {
            return;
        };
        {
            let mut g = self.shared.lock().unwrap();
            if g.log.len() < LOG_CAP {
                g.log.push((now, ev.clone()));
            }
        }
        let decisions = sched.handle(now, ev);
        self.execute(now, decisions);
    }

    fn execute(&mut self, now: i64, decisions: Vec<Decision>) {
        let mut acks = Vec::new();
        for d in &decisions {
            self.record(now, d);
            if let Some(ack) = self.apply(now, d) {
                acks.push(ack);
            }
        }
        if acks.is_empty() {
            return;
        }
        // Publish first, reply second: a caller that sees the acknowledgement must also see the
        // edited playlist and view in `playlist()` / `view()`. This runs after every decision of
        // the pass so the snapshot includes all of them (`taking` included).
        self.refresh_view(now);
        for (reply, result) in acks {
            let _ = reply.send(result);
        }
    }

    /// Carries out one decision. Control replies are returned instead of sent so that
    /// `execute` can publish the new view before the caller is acknowledged.
    fn apply(&mut self, now: i64, d: &Decision) -> Option<Ack> {
        match d {
            Decision::Resolve { slot, .. } => {
                if self.taking_item.as_deref() == Some(slot.item_id.as_str()) {
                    self.taking = Some(slot.clone());
                }
                self.preload(slot.seq, &slot.item_id, slot.index)
            }
            Decision::ItemStarted { slot, at_ns, .. } => {
                self.expected_start.insert(slot.seq, *at_ns);
                if self.taking.as_ref().is_some_and(|t| t.seq == slot.seq) {
                    self.taking = None;
                    self.taking_item = None;
                }
                self.link.send(EngineCmd::StartAt {
                    seq: slot.seq,
                    at_ns: *at_ns,
                });
            }
            Decision::ItemEnded { slot, at_ns } | Decision::CutTo { slot, at_ns, .. } => {
                self.link.send(EngineCmd::EndAt {
                    seq: slot.seq,
                    at_ns: *at_ns,
                });
            }
            Decision::ItemTruncated {
                slot, new_end_ns, ..
            } => {
                self.link.send(EngineCmd::EndAt {
                    seq: slot.seq,
                    at_ns: *new_end_ns,
                });
            }
            Decision::ItemSkipped { slot, .. } => {
                self.link.send(EngineCmd::Cancel { seq: slot.seq });
            }
            Decision::CancelResolve { seq } => {
                self.link.send(EngineCmd::Cancel { seq: *seq });
            }
            Decision::FillStarted { at_ns, .. } => {
                self.link.send(EngineCmd::Fill { at_ns: *at_ns });
            }
            Decision::PlaylistEnded { .. } | Decision::Stopped { .. } => {
                self.ended = true;
                self.link.send(EngineCmd::Finish);
            }
            Decision::EditApplied {
                request_id,
                revision,
                frozen_until_ns,
                effect,
                item_id,
                expected_at_ns,
            } => {
                if *effect == EffectKind::Took && expected_at_ns.is_none() {
                    self.taking_item = item_id.clone();
                }
                let _ = now;
                let p = self.pending.remove(request_id)?;
                let effects = vec![EditEffect {
                    kind: *effect,
                    item_id: item_id.clone(),
                    expected_at_ns: *expected_at_ns,
                }];
                return Some((
                    p.reply,
                    Ok(EditApplied {
                        revision: *revision,
                        frozen_until_ns: *frozen_until_ns,
                        effects,
                        expected_at_ns: *expected_at_ns,
                        unverified_items: p.unverified,
                    }),
                ));
            }
            Decision::EditRejected {
                request_id,
                rejection,
            } => {
                let p = self.pending.remove(request_id)?;
                return Some((p.reply, Err(ControlError::Rejected(rejection.clone()))));
            }
            Decision::Cue(cue) => {
                self.link.send(EngineCmd::Cue { cue: cue.clone() });
            }
            Decision::CueCancel {
                event_id,
                kind,
                send_by_ns,
            } => {
                self.link.send(EngineCmd::CueCancel {
                    event_id: *event_id,
                    kind: *kind,
                    send_by_ns: *send_by_ns,
                });
            }
            Decision::ForceIdr { at_ns } => {
                self.link.send(EngineCmd::ForceIdr { at_ns: *at_ns });
            }
            Decision::ResolveWindow { slot, window } => {
                self.resolve_window(slot.seq, window.clone())
            }
            Decision::LiveAnchor {
                slot,
                at_ns,
                flow_ns,
            } => {
                let feed = self.live_feeds.lock().unwrap().get(&slot.seq).cloned();
                match feed {
                    Some(f) => f.set_anchor(*at_ns, *flow_ns),
                    None => {
                        tracing::warn!(seq = slot.seq, "live anchor for a clip that is not open")
                    }
                }
            }
            // LiveStarved / LiveResumed / LiveResynced and CueMissed are recorded as events only.
            _ => {}
        }
        None
    }

    /// Resolves a live window on the runtime (long-poll included) and reports it back.
    fn resolve_window(&mut self, seq: u64, req: playout_core::WindowRequest) {
        let Some(item) = self.sched.as_ref().and_then(|s| {
            s.playlist()
                .items
                .iter()
                .find(|i| i.id == req.item_id)
                .cloned()
        }) else {
            return;
        };
        let (resolver, tx) = (self.resolver.clone(), self.tx.clone());
        let limit = self.cfg.resolve_timeout + Duration::from_millis(req.wait_ms);
        self.rt.spawn(async move {
            let result =
                match tokio::time::timeout(limit, resolver.resolve_window(&item, &req)).await {
                    Ok(Ok(w)) => Ok(w),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("window resolution timed out".to_string()),
                };
            let _ = tx.send(Msg::Window { seq, result });
        });
    }

    /// Opens the slot's clip on the engine's worker thread.
    fn preload(&mut self, seq: u64, item_id: &str, index: usize) {
        self.preloading.insert(seq, item_id.to_string());
        let Some(item) = self
            .sched
            .as_ref()
            .and_then(|s| s.playlist().items.iter().find(|i| i.id == item_id).cloned())
        else {
            tracing::error!(item = %item_id, "resolve requested for an unknown item");
            return;
        };
        let open = if item.tams.is_live() {
            make_open_live(seq, item, self.cfg.clone(), self.live_feeds.clone())
        } else {
            make_open(
                self.resolver.clone(),
                self.rt.clone(),
                item,
                self.cfg.clone(),
            )
        };
        self.link.send(EngineCmd::Preload {
            seq,
            open: crate::engine::ClipOpen {
                label: item_label(item_id),
                item_id: Some(item_id.to_string()),
                index: Some(index),
                open,
            },
        });
    }

    fn record(&mut self, now: i64, d: &Decision) {
        let Some((kind, at, item, detail)) = describe(d, now) else {
            return;
        };
        match kind.as_str() {
            "item_skipped" | "take_timed_out" | "edit_rejected" | "hard_time_missed" => {
                tracing::warn!(kind = %kind, at_ns = at, item = ?item, detail = %detail, "scheduler")
            }
            _ => {
                tracing::info!(kind = %kind, at_ns = at, item = ?item, detail = %detail, "scheduler")
            }
        }
        // A `cue` decision is only the plan: `cue_sent` is recorded when the section is injected.
        if kind == "cue" {
            return;
        }
        self.push_event(&kind, at, item, detail);
    }

    fn push_event(
        &mut self,
        kind: &str,
        at_ns: i64,
        item_id: Option<String>,
        detail: serde_json::Value,
    ) {
        let mut g = self.shared.lock().unwrap();
        let id = g.next_event_id;
        g.next_event_id += 1;
        if g.events.len() >= self.cfg.event_capacity {
            g.events.pop_front();
        }
        g.events.push_back(StatusEvent {
            id,
            at_ns,
            kind: kind.to_string(),
            item_id,
            detail,
        });
    }

    fn refresh_view(&mut self, now: i64) {
        let Some(s) = self.sched.as_ref() else {
            return;
        };
        let pl = s.playlist();
        let on_air = s.current();
        let next: Vec<_> = s
            .timeline(6)
            .into_iter()
            .skip(usize::from(on_air.is_some()))
            .collect();
        let frozen = s.editability(now).frozen_until_ns;
        let rev = pl.revision;
        let mut g = self.shared.lock().unwrap();
        if g.playlist.revision != rev || *g.playlist != *pl {
            g.playlist = Arc::new(pl.clone());
        }
        g.view = ControlView {
            revision: rev,
            on_air,
            next,
            frozen_until_ns: frozen,
            now_ns: now,
            timeline_origin_unix_ns: self.origin_unix_ns,
            live_head_lag_ns: s
                .live_status(now)
                .and_then(|l| l.head_ns.map(|h| h - l.playhead_flow_ns)),
            pending_cues: s.pending_cues(),
            taking: s.taking().or_else(|| self.taking.clone()),
        };
    }
}

/// Event kind (snake_case of the decision), time, item and details of a decision worth recording.
fn describe(d: &Decision, now: i64) -> Option<(String, i64, Option<String>, serde_json::Value)> {
    if matches!(d, Decision::Resolve { .. } | Decision::CancelResolve { .. }) {
        return None;
    }
    let v = serde_json::to_value(d).ok()?;
    let (name, mut inner) = match v {
        serde_json::Value::Object(m) => m.into_iter().next()?,
        serde_json::Value::String(s) => (s, serde_json::Value::Object(Default::default())),
        _ => return None,
    };
    let kind = snake(&name);
    let obj = inner.as_object_mut()?;
    let at = ["at_ns", "new_end_ns", "send_by_ns", "planned_ns"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_i64()))
        .unwrap_or(now);
    let item = obj
        .get("slot")
        .and_then(|s| s.get("item_id"))
        .and_then(|i| i.as_str())
        .map(str::to_string)
        .or_else(|| {
            obj.get("item_id")
                .and_then(|i| i.as_str())
                .map(str::to_string)
        });
    if let Some(slot) = obj.remove("slot") {
        if let Some(seq) = slot.get("seq") {
            obj.insert("seq".into(), seq.clone());
        }
    }
    obj.remove("at_ns");
    // Hard-time and take cuts report the expected time of the transition.
    if kind == "cut_to" {
        obj.insert("expected_at_ns".into(), at.into());
    }
    if let (Some(a), Some(b)) = (
        obj.get("planned_ns").and_then(|v| v.as_i64()),
        obj.get("actual_ns").and_then(|v| v.as_i64()),
    ) {
        obj.insert("error_ns".into(), (b - a).into());
    }
    Some((kind, at, item, inner))
}

fn snake(s: &str) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Builds the opener of an item's clip: resolve (with timeout), re-resolve on expired presigned URLs
/// (at most once per 2 s however many segments ask), then fetch and pre-roll.
fn make_open<R: ClipResolver>(
    resolver: Arc<R>,
    handle: tokio::runtime::Handle,
    item: PlaylistItem,
    cfg: Arc<DriverConfig>,
) -> crate::engine::OpenFn {
    Box::new(move |ctx| {
        let item_id = item.id.clone();
        let skip = |msg: String| ClipError::Resolve {
            item_id: item_id.clone(),
            msg,
            fallback: Duration::from_secs(2),
        };
        tracing::info!(item = %item_id, "resolving playlist item");
        if !item.tams.subtitle_flows.is_empty() {
            tracing::warn!(
                item = %item_id,
                count = item.tams.subtitle_flows.len(),
                "subtitle_flows is set but subtitles are not emitted yet (#37); ignoring"
            );
        }
        let resolved = handle.block_on(async {
            match tokio::time::timeout(cfg.resolve_timeout, resolver.resolve(&item)).await {
                Ok(r) => r,
                Err(_) => Err(ResolveError::Timeout(cfg.resolve_timeout)),
            }
        });
        let mut clip = resolved.map_err(|e| skip(e.to_string()))?;
        clip.item_id = item_id.clone();
        let fresh: Arc<Mutex<Option<(Instant, ResolvedClip)>>> = Default::default();
        let refresh: UrlRefresh = {
            let (resolver, handle, item) = (resolver.clone(), handle.clone(), item.clone());
            let timeout = cfg.resolve_timeout;
            Arc::new(move |seg| {
                let mut g = fresh.lock().unwrap();
                if g.as_ref()
                    .is_none_or(|(t, _)| t.elapsed() > Duration::from_secs(2))
                {
                    let r = handle.block_on(async {
                        tokio::time::timeout(timeout, resolver.resolve(&item)).await
                    });
                    match r {
                        Ok(Ok(c)) => *g = Some((Instant::now(), c)),
                        _ => return None,
                    }
                }
                g.as_ref().and_then(|(_, c)| {
                    c.segments
                        .iter()
                        .find(|s| s.object_id == seg.object_id)
                        .map(|s| s.urls.clone())
                })
            })
        };
        open_clip_with(&clip, ctx, &cfg.segment, Some(refresh))
    })
}

/// Opener of a live item: no resolution up front. The clip is created empty and registered under its
/// slot sequence; window results and anchors arrive through its [`crate::segment::LiveFeed`].
fn make_open_live(
    seq: u64,
    item: PlaylistItem,
    cfg: Arc<DriverConfig>,
    feeds: LiveFeeds,
) -> crate::engine::OpenFn {
    Box::new(move |ctx| {
        let dec = crate::segment::open_live_clip(&item.id, ctx, &cfg.segment, None)?;
        if let Some(f) = dec.live.clone() {
            feeds.lock().unwrap().insert(seq, f);
        }
        Ok(dec)
    })
}

#[allow(dead_code)]
fn effect_for(reason: CutReason) -> EffectKind {
    match reason {
        CutReason::Cut => EffectKind::Cut,
        _ => EffectKind::Took,
    }
}

#[allow(dead_code)]
fn _unused(_: EditRejection) {}

#[cfg(test)]
mod tests {
    use super::*;
    use playout_core::FlowFormat;

    /// Pre-flight result per item id; `slow` items never answer in time.
    struct Fake;

    impl ClipResolver for Fake {
        async fn resolve(&self, _: &PlaylistItem) -> Result<ResolvedClip, ResolveError> {
            Err(ResolveError::Other("unused".into()))
        }
        async fn preflight(
            &self,
            item: &PlaylistItem,
            _: &FlowFormat,
        ) -> Result<Preflight, ResolveError> {
            let ok = Preflight {
                covers_timerange: true,
                format_ok: true,
                segments_found: 3,
            };
            match item.id.as_str() {
                "ok" => Ok(ok),
                "badfmt" => Ok(Preflight {
                    format_ok: false,
                    ..ok
                }),
                "empty" => Ok(Preflight {
                    covers_timerange: false,
                    segments_found: 0,
                    ..ok
                }),
                "gone" => Err(ResolveError::Gone("flow".into())),
                "notfound" => Err(ResolveError::NotFound("flow".into())),
                "mismatch" => Err(ResolveError::FormatMismatch("1080p".into())),
                "down" => Err(ResolveError::Unavailable("gateway 500".into())),
                "slow" => {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(ok)
                }
                _ => Err(ResolveError::Other("boom".into())),
            }
        }
    }

    fn item(id: &str) -> PlaylistItem {
        PlaylistItem {
            id: id.into(),
            ..Default::default()
        }
    }

    async fn run(ids: &[&str]) -> Result<Vec<String>, ControlError> {
        let f = preflight_fn(Arc::new(Fake), FlowFormat::default());
        preflight_items(
            &f,
            ids.iter().map(|i| item(i)).collect(),
            8,
            Duration::from_millis(200),
        )
        .await
    }

    #[tokio::test]
    async fn definite_answers_reject() {
        assert!(matches!(
            run(&["ok", "badfmt"]).await,
            Err(ControlError::FormatMismatch { item_id, .. }) if item_id == "badfmt"
        ));
        for gone in ["gone", "notfound", "empty"] {
            assert!(
                matches!(run(&["ok", gone]).await, Err(ControlError::ItemGone { item_id }) if item_id == gone),
                "{gone}"
            );
        }
        assert!(matches!(
            run(&["mismatch"]).await,
            Err(ControlError::FormatMismatch { detail, .. }) if detail == "1080p"
        ));
        // The first problem in item order is reported.
        assert!(matches!(
            run(&["gone", "badfmt"]).await,
            Err(ControlError::ItemGone { .. })
        ));
    }

    #[tokio::test]
    async fn unknown_answers_never_reject() {
        // Unavailable, timeout and other errors: applied, listed as unverified, in item order.
        let r = run(&["ok", "down", "slow", "other"]).await.unwrap();
        assert_eq!(r, vec!["down", "slow", "other"]);
        assert_eq!(run(&[]).await.unwrap(), Vec::<String>::new());
        assert!(run(&["ok"]).await.unwrap().is_empty());
    }
}
