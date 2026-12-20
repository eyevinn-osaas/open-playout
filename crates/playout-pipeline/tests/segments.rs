//! M2 tests: segment clips and playlists played from a local HTTP server that serves
//! MPEG-TS segments (1280x720@25 H.264 + AAC 48 kHz) generated with videotestsrc /
//! audiotestsrc. Frame-exactness is proven by comparing decoded frame hashes against a
//! reference decode of the same segments; continuity by analysing the produced TS.
// Newer clippy suggests std APIs newer than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use playout_core::control::ControlError;
use playout_core::scheduler::{FillPolicy, SchedulerConfig};
use playout_core::{MediaSegment, Playlist, PlaylistItem, ResolvedClip};
use playout_pipeline::*;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SEC: i64 = 1_000_000_000;
const FRAME: i64 = 40_000_000;
const FLOW_BASE: i64 = 1_000 * SEC;

fn init() {
    // The test server is on loopback: never go through a proxy configured in the environment.
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
    gst::init().unwrap();
    // Engine warnings/errors (e.g. why a segment was filled) show up in the output of failing tests.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_test_writer()
        .try_init();
}

/// Engine tests run one at a time: each runs a real-time 720p encoder.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------------
// Test HTTP server (std only)
// ---------------------------------------------------------------------------------

#[derive(Clone)]
enum Route {
    Body(Arc<Vec<u8>>),
    Status(u16),
    /// Fails with `status` this many times, then serves the body.
    Flaky {
        remaining: Arc<AtomicI32>,
        status: u16,
        body: Arc<Vec<u8>>,
    },
}

#[derive(Debug, Clone)]
struct Req {
    path: String,
    headers: Vec<String>,
}

struct TestServer {
    port: u16,
    routes: Arc<Mutex<HashMap<String, Route>>>,
    reqs: Arc<Mutex<Vec<Req>>>,
    stop: Arc<AtomicBool>,
}

impl TestServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let routes: Arc<Mutex<HashMap<String, Route>>> = Default::default();
        let reqs: Arc<Mutex<Vec<Req>>> = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (routes, reqs, stop) = (routes.clone(), reqs.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((conn, _)) => {
                            let (routes, reqs) = (routes.clone(), reqs.clone());
                            std::thread::spawn(move || serve(conn, routes, reqs));
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }
        Self {
            port,
            routes,
            reqs,
            stop,
        }
    }

    fn route(&self, path: &str, r: Route) {
        self.routes.lock().unwrap().insert(path.to_string(), r);
    }

    /// Presigned-looking URL: the query carries a secret that must never be logged.
    fn url(&self, path: &str) -> String {
        format!(
            "http://127.0.0.1:{}{path}?X-Amz-Signature=SECRET{}",
            self.port,
            path.len()
        )
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn serve(conn: TcpStream, routes: Arc<Mutex<HashMap<String, Route>>>, reqs: Arc<Mutex<Vec<Req>>>) {
    // Accepted sockets inherit the listener's non-blocking mode on BSD/macOS.
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut rd = BufReader::new(conn.try_clone().unwrap());
    let mut line = String::new();
    if rd.read_line(&mut line).is_err() {
        return;
    }
    let target = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut headers = vec![];
    loop {
        let mut h = String::new();
        if rd.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        headers.push(h.trim().to_ascii_lowercase());
    }
    reqs.lock().unwrap().push(Req {
        path: target.clone(),
        headers,
    });
    let path = target.split('?').next().unwrap().to_string();
    let route = routes.lock().unwrap().get(&path).cloned();
    let (status, body): (u16, Arc<Vec<u8>>) = match route {
        Some(Route::Body(b)) => (200, b),
        Some(Route::Status(s)) => (s, Arc::new(vec![])),
        Some(Route::Flaky {
            remaining,
            status,
            body,
        }) => {
            if remaining.fetch_sub(1, Ordering::AcqRel) > 0 {
                (status, Arc::new(vec![]))
            } else {
                (200, body)
            }
        }
        None => (404, Arc::new(vec![])),
    };
    let mut out = conn;
    let _ = write!(
        out,
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = out.write_all(&body);
    let _ = out.flush();
    let mut sink = [0u8; 64];
    let _ = rd.get_mut().read(&mut sink);
}

// ---------------------------------------------------------------------------------
// Segment generation and reference decode
// ---------------------------------------------------------------------------------

/// One generated 2 s MPEG-TS object plus its reference decode.
struct Seg {
    bytes: Arc<Vec<u8>>,
    /// Object-time PTS of the first video frame.
    first_pts: i64,
    /// Hash of every decoded I420 frame, in presentation order.
    frames: Vec<u64>,
}

fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    b.hash(&mut h);
    h.finish()
}

fn run_to_eos(p: &gst::Pipeline) {
    p.set_state(gst::State::Playing).unwrap();
    for m in p
        .bus()
        .unwrap()
        .iter_timed(gst::ClockTime::from_seconds(60))
    {
        match m.view() {
            gst::MessageView::Eos(_) => break,
            gst::MessageView::Error(e) => panic!("pipeline failed: {} {:?}", e.error(), e.debug()),
            _ => {}
        }
    }
    p.set_state(gst::State::Null).unwrap();
}

/// `pattern`: videotestsrc pattern; `base_ns`: object timestamp base.
fn gen_segment(dir: &Path, name: &str, pattern: &str, base_ns: i64) -> Seg {
    init();
    let path = dir.join(name);
    let desc = format!(
        "videotestsrc num-buffers=50 pattern={pattern} timestamp-offset={base_ns} \
         ! video/x-raw,width=1280,height=720,framerate=25/1,format=I420 \
         ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=25 bframes=0 bitrate=3000 \
         ! h264parse ! mux. \
         audiotestsrc num-buffers=94 samplesperbuffer=1024 freq=440 timestamp-offset={base_ns} \
         ! audio/x-raw,rate=48000,channels=2 ! audioconvert ! avenc_aac ! aacparse ! mux. \
         mpegtsmux name=mux ! filesink location={}",
        path.display()
    );
    let p = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    run_to_eos(&p);
    let bytes = std::fs::read(&path).unwrap();
    let (_, frames) = reference_decode(&path);
    assert_eq!(frames.len(), 50, "reference decode of {name}");
    // Container PTS (what TAMS ts_offset refers to), not GStreamer's rebased PTS.
    let first_pts = scan_ts_pts(&bytes).video_min.unwrap();
    Seg {
        bytes: Arc::new(bytes),
        first_pts,
        frames,
    }
}

fn reference_decode(path: &Path) -> (i64, Vec<u64>) {
    let desc = format!(
        "filesrc location={} ! tsdemux ! h264parse ! avdec_h264 ! videoconvert \
         ! video/x-raw,format=I420 ! appsink name=s sync=false",
        path.display()
    );
    let p = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let got: Arc<Mutex<Vec<(i64, u64)>>> = Default::default();
    let sink = p
        .by_name("s")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let g = got.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buf = sample.buffer().unwrap();
                let map = buf.map_readable().unwrap();
                g.lock().unwrap().push((
                    buf.pts().unwrap().nseconds() as i64,
                    hash_bytes(map.as_slice()),
                ));
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    run_to_eos(&p);
    let v = got.lock().unwrap();
    (v[0].0, v.iter().map(|x| x.1).collect())
}

/// Four distinct noise segments (unique frames), generated once and shared by all tests.
fn pool() -> &'static Vec<Seg> {
    static POOL: OnceLock<Vec<Seg>> = OnceLock::new();
    POOL.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        // Different object timestamp bases: every segment boundary is a discontinuity
        // in object time that ts_offset has to absorb.
        [3 * SEC, 10 * SEC, SEC, 20 * SEC]
            .iter()
            .enumerate()
            .map(|(i, base)| gen_segment(dir.path(), &format!("s{i}.ts"), "snow", *base))
            .collect()
    })
}

/// Registers segments of an item on the server; segment k covers
/// `[flow_base + 2k s, + 2 s)` on the flow timeline.
fn publish(server: &TestServer, item: &str, segs: &[&Seg], flow_base: i64) -> Vec<MediaSegment> {
    segs.iter()
        .enumerate()
        .map(|(k, s)| {
            let path = format!("/{item}/{k}.ts");
            server.route(&path, Route::Body(s.bytes.clone()));
            let start = flow_base + k as i64 * 2 * SEC;
            MediaSegment {
                object_id: format!("{item}-{k}"),
                urls: vec![server.url(&path)],
                start_ns: start,
                end_ns: start + 2 * SEC,
                ts_offset_ns: start - s.first_pts,
                object_range_ns: None,
            }
        })
        .collect()
}

fn format_720p() -> playout_core::FlowFormat {
    playout_core::FlowFormat {
        width: Some(1280),
        height: Some(720),
        frame_rate: Some((25, 1)),
        video_codec: Some("video/h264".into()),
        container: Some("video/mp2t".into()),
        audio_channels: Some(2),
        audio_sample_rate: Some(48_000),
    }
}

fn clip(item: &str, segments: Vec<MediaSegment>, in_ns: i64, out_ns: i64) -> ResolvedClip {
    ResolvedClip {
        item_id: item.into(),
        format: format_720p(),
        segments,
        in_ns,
        out_ns,
    }
}

fn fast_http() -> SegmentConfig {
    SegmentConfig {
        http: HttpConfig {
            connect_timeout: Duration::from_secs(1),
            request_timeout: Duration::from_secs(10),
            max_rounds: 3,
            backoff_initial: Duration::from_millis(20),
            backoff_max: Duration::from_millis(100),
            ..HttpConfig::default()
        },
        stall_timeout: Duration::from_secs(4),
        ..SegmentConfig::default()
    }
}

// ---------------------------------------------------------------------------------
// Draining a decoder directly
// ---------------------------------------------------------------------------------

struct Drained {
    frames: Vec<gst::Buffer>,
    audio_samples: usize,
}

fn drain(dec: &ClipDecoder) -> Drained {
    let (vq, aq) = (dec.video.as_ref().unwrap(), dec.audio.as_ref().unwrap());
    let mut frames = vec![];
    let mut audio_bytes = 0usize;
    let end = Instant::now() + Duration::from_secs(30);
    while !(vq.is_drained() && aq.is_drained()) {
        assert!(Instant::now() < end, "decoder did not finish");
        assert!(dec.poll_error().is_none(), "{:?}", dec.poll_error());
        let mut any = false;
        while let Some(b) = vq.pop() {
            frames.push(b);
            any = true;
        }
        while let Some(b) = aq.pop() {
            audio_bytes += b.size();
            any = true;
        }
        if !any {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    Drained {
        frames,
        audio_samples: audio_bytes / 8,
    }
}

fn frame_hash(b: &gst::Buffer) -> u64 {
    hash_bytes(b.map_readable().unwrap().as_slice())
}

fn open(
    c: &ResolvedClip,
    cfg: &SegmentConfig,
    status: &StatusHandle,
) -> Result<ClipDecoder, ClipError> {
    open_clip(
        c,
        &OpenCtx {
            format: ProgramFormat::default(),
            queues: QueueSizes::default(),
            status: status.clone(),
        },
        cfg,
    )
}

/// All reference frame hashes of segments `0..n` of the pool in flow order.
fn reference(n: usize) -> Vec<u64> {
    pool()[..n].iter().flat_map(|s| s.frames.clone()).collect()
}

// ---------------------------------------------------------------------------------
// Tests: clip level
// ---------------------------------------------------------------------------------

#[test]
fn multi_segment_clip_is_trimmed_to_exact_frames() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool().iter().collect();
    let media = publish(&server, "a", &segs, FLOW_BASE);
    let reference = reference(4);

    // Frame aligned, mid-segment on both ends: 2.48 s .. 6.20 s = frames 62..155.
    let c = clip(
        "a",
        media.clone(),
        FLOW_BASE + 2_480_000_000,
        FLOW_BASE + 6_200_000_000,
    );
    let status = StatusHandle::default();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    assert_eq!(d.frames.len(), 93);
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    assert_eq!(
        got,
        reference[62..155],
        "trimmed frames are not the expected source frames"
    );
    // Matching audio span, to the sample: 3.72 s * 48 kHz.
    assert_eq!(d.audio_samples, 178_560);
    let st = status.snapshot();
    assert_eq!(st.fill_video_frames, 0, "{st:?}");
    assert_eq!(st.segments_failed, 0);

    // In-point between frames: first frame at or after it (2.52 s = frame 63), out 6.20.
    let c = clip(
        "a",
        media,
        FLOW_BASE + 2_490_000_000,
        FLOW_BASE + 6_200_000_000,
    );
    let dec = open(&c, &fast_http(), &StatusHandle::default()).unwrap();
    let d = drain(&dec);
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    assert_eq!(got, reference[63..155]);
    assert_eq!(d.audio_samples, 178_080); // 3.71 s
}

#[test]
fn url_failover_retry_and_no_credentials() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool()[..3].iter().collect();
    let mut media = publish(&server, "f", &segs, FLOW_BASE);
    let good0 = media[0].urls[0].clone();
    // seg0: dead host, then HTTP 500, then the good URL.
    media[0].urls = vec![
        "http://127.0.0.1:1/dead.ts?X-Amz-Signature=SECRETDEAD".into(),
        server.url("/err500.ts"),
        good0,
    ];
    server.route("/err500.ts", Route::Status(500));
    // seg1: transient 503 twice, then ok (single URL: retried with backoff).
    let body1 = pool()[1].bytes.clone();
    server.route(
        "/f/1.ts",
        Route::Flaky {
            remaining: Arc::new(AtomicI32::new(2)),
            status: 503,
            body: body1,
        },
    );
    // seg2: first URL expired (403 is permanent for that URL), failover to a mirror.
    let good2 = media[2].urls[0].clone();
    server.route("/exp.ts", Route::Status(403));
    media[2].urls = vec![server.url("/exp.ts"), good2];

    let c = clip("f", media, FLOW_BASE, FLOW_BASE + 6 * SEC);
    let status = StatusHandle::default();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    assert_eq!(d.frames.len(), 150);
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    assert_eq!(got, reference(3), "all segments must arrive in order");
    let st = status.snapshot();
    assert_eq!(st.segments_failed, 0, "{st:?}");
    assert_eq!(st.fill_video_frames, 0);
    assert!(st.url_failovers >= 3, "{st:?}"); // seg0: 2, seg2: 1
    assert!(st.segment_retries >= 2, "{st:?}"); // seg0 round 2 not needed; seg1: 2 retries
                                                // No credentials of ours reach the storage URLs; the presigned query does.
    let reqs = server.reqs.lock().unwrap();
    assert!(!reqs.is_empty());
    for r in reqs.iter() {
        assert!(r.path.contains("X-Amz-Signature="), "{r:?}");
        for h in &r.headers {
            assert!(
                !h.starts_with("authorization")
                    && !h.starts_with("cookie")
                    && !h.starts_with("x-jwt"),
                "credential header sent to presigned URL: {h}"
            );
        }
    }
}

#[test]
fn dead_segments_are_filled_counted_and_do_not_stop_the_clip() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool().iter().collect();
    let media = {
        let mut m = publish(&server, "d", &segs, FLOW_BASE);
        // seg1: gone (404 on every URL). seg3: not MPEG-TS at all.
        server.route("/d/1.ts", Route::Status(404));
        server.route("/d/3.ts", Route::Body(Arc::new(vec![0x42; 50_000])));
        m[1].urls.push(server.url("/d/1b.ts")); // second URL, also unknown -> 404
        m
    };
    let c = clip("d", media, FLOW_BASE, FLOW_BASE + 8 * SEC);
    let status = StatusHandle::default();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    assert_eq!(
        d.frames.len(),
        200,
        "clip length must be exact despite dead segments"
    );
    assert_eq!(d.audio_samples, 8 * 48_000);
    let refs = reference(4);
    let hashes: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    assert_eq!(hashes[..50], refs[..50]);
    assert_eq!(hashes[100..150], refs[100..150]);
    for b in d.frames[50..100].iter().chain(&d.frames[150..200]) {
        let m = b.map_readable().unwrap();
        assert!(
            m.as_slice()[..1280 * 720].iter().all(|&y| y == 16),
            "fill must be black"
        );
    }
    let st = status.snapshot();
    assert_eq!(st.segments_failed, 2, "{st:?}");
    assert_eq!(st.fill_video_frames, 100, "{st:?}");
    assert!(st.fill_audio_chunks >= 180, "{st:?}");
    assert_eq!(
        st.events
            .iter()
            .filter(|e| e.kind == EventKind::SegmentFailed)
            .count(),
        2
    );
    // Query strings (the presigned secret) never reach status text.
    let text = format!("{st:?}");
    assert!(!text.contains("SECRET"), "{text}");
}

#[test]
fn format_mismatch_is_rejected_before_air() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool()[..1].iter().collect();
    let media = publish(&server, "m", &segs, FLOW_BASE);
    let mut c = clip("m", media, FLOW_BASE, FLOW_BASE + 2 * SEC);
    c.format.width = Some(1920);
    c.format.height = Some(1080);
    let e = open(&c, &fast_http(), &StatusHandle::default())
        .err()
        .unwrap();
    assert!(matches!(e, ClipError::FormatMismatch { .. }), "{e}");
    assert!(e.to_string().contains("1920x1080") && e.to_string().contains("no scaling"));
    assert!(
        server.reqs.lock().unwrap().is_empty(),
        "must not fetch before validating"
    );
    c.format = format_720p();
    c.format.frame_rate = Some((30000, 1001));
    let e = open(&c, &fast_http(), &StatusHandle::default())
        .err()
        .unwrap();
    assert!(e.to_string().contains("frame rate"), "{e}");
}

// ---------------------------------------------------------------------------------
// Tests: playlist through the engine
// ---------------------------------------------------------------------------------

struct MapResolver {
    clips: HashMap<String, ResolvedClip>,
    failing: HashSet<String>,
    calls: Mutex<Vec<String>>,
    /// Resolve latency per item (cold take tests).
    delays: HashMap<String, Duration>,
}

impl ClipResolver for MapResolver {
    async fn resolve(&self, item: &PlaylistItem) -> Result<ResolvedClip, ResolveError> {
        self.calls.lock().unwrap().push(item.id.clone());
        if let Some(d) = self.delays.get(&item.id) {
            tokio::time::sleep(*d).await;
        }
        if self.failing.contains(&item.id) {
            return Err(ResolveError::NotFound(format!("flow of {}", item.id)));
        }
        self.clips
            .get(&item.id)
            .cloned()
            .ok_or_else(|| ResolveError::NotFound(item.id.clone()))
    }
}

fn playlist(ids: &[&str], looping: bool) -> Playlist {
    let items: Vec<String> = ids
        .iter()
        .map(|id| {
            format!(
                r#"{{"id":"{id}","tams":{{"store":"http://unused","flow_id":"11111111-1111-4111-8111-111111111111","timerange":"[0:0_1:0)"}}}}"#
            )
        })
        .collect();
    Playlist::from_json(&format!(
        r#"{{"id":"pl","loop":{looping},"items":[{}]}}"#,
        items.join(",")
    ))
    .unwrap()
}

fn engine_cfg(out: &Path) -> PlayoutConfig {
    let mut p = ProgramConfig::new(ProgramFormat::default(), Output::File(out.to_path_buf()));
    p.video_bitrate_kbps = 3000;
    PlayoutConfig::new(p)
}

struct TsInfo {
    video_pts: Vec<i64>,
    audio_pts: Vec<i64>,
}

fn analyze_ts(path: &Path) -> TsInfo {
    let desc = format!(
        "filesrc location={} ! tsdemux name=d \
         d. ! queue ! h264parse ! appsink name=v sync=false \
         d. ! queue ! aacparse ! appsink name=a sync=false",
        path.display()
    );
    let p = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let vals: Arc<Mutex<(Vec<i64>, Vec<i64>)>> = Default::default();
    for (name, is_video) in [("v", true), ("a", false)] {
        let sink = p
            .by_name(name)
            .unwrap()
            .downcast::<gst_app::AppSink>()
            .unwrap();
        let vals = vals.clone();
        sink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |s| {
                    let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if let Some(pts) = sample.buffer().and_then(|b| b.pts()) {
                        let mut v = vals.lock().unwrap();
                        if is_video {
                            v.0.push(pts.nseconds() as i64)
                        } else {
                            v.1.push(pts.nseconds() as i64)
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );
    }
    run_to_eos(&p);
    let v = vals.lock().unwrap();
    TsInfo {
        video_pts: v.0.clone(),
        audio_pts: v.1.clone(),
    }
}

fn assert_continuous(ts: &TsInfo) {
    for w in ts.video_pts.windows(2) {
        assert_eq!(w[1] - w[0], FRAME, "video PTS gap: {} -> {}", w[0], w[1]);
    }
    for w in ts.audio_pts.windows(2) {
        let d = w[1] - w[0];
        assert!(
            (d - 21_333_333).abs() < 100_000,
            "audio PTS gap {d} ns at {}",
            w[0]
        );
    }
}

fn wait_finished(p: &Playout, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !p.is_finished() {
        assert!(
            Instant::now() < end,
            "playout did not finish: {:?}",
            p.status()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct World {
    rt: tokio::runtime::Runtime,
    server: TestServer,
}

fn world() -> World {
    init();
    World {
        rt: tokio::runtime::Runtime::new().unwrap(),
        server: TestServer::start(),
    }
}

/// A playlist played by the scheduler driver on a commanded engine writing a TS file.
struct Run {
    playout: Playout,
    _driver: SchedulerDriver<MapResolver>,
    ctl: PlayoutController,
    resolver: Arc<MapResolver>,
}

fn start_run(w: &World, pl: &Playlist, resolver: MapResolver, out: &Path) -> Run {
    let resolver = Arc::new(resolver);
    let playout = Playout::start_commanded(engine_cfg(out)).unwrap();
    let (driver, ctl) = SchedulerDriver::start_with(
        &playout,
        SchedulerConfig {
            fill: FillPolicy::Fixed(400_000_000),
            ..SchedulerConfig::default()
        },
        pl.clone(),
        resolver.clone(),
        w.rt.handle().clone(),
        DriverConfig {
            segment: fast_http(),
            ..DriverConfig::default()
        },
    )
    .unwrap();
    Run {
        playout,
        _driver: driver,
        ctl,
        resolver,
    }
}

#[test]
fn three_item_playlist_is_gapless_with_exact_frame_count() {
    let _g = serial();
    let w = world();
    let pool = pool();
    // a: 2 segments trimmed mid-segment: 0.0 .. 3.0 s = 75 frames
    // b: 2 segments, 0.2 .. 3.0 s = 70 frames
    // c: 1 segment, full 2 s = 50 frames
    let a = clip(
        "a",
        publish(&w.server, "a", &[&pool[0], &pool[1]], FLOW_BASE),
        FLOW_BASE,
        FLOW_BASE + 3 * SEC,
    );
    let b = clip(
        "b",
        publish(&w.server, "b", &[&pool[2], &pool[3]], FLOW_BASE + 500 * SEC),
        FLOW_BASE + 500 * SEC + 200_000_000,
        FLOW_BASE + 503 * SEC,
    );
    let c = clip(
        "c",
        publish(&w.server, "c", &[&pool[1]], FLOW_BASE + 900 * SEC),
        FLOW_BASE + 900 * SEC,
        FLOW_BASE + 902 * SEC,
    );
    let expected_frames = 75 + 70 + 50;
    let pl = playlist(&["a", "b", "c"], false);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let run = start_run(
        &w,
        &pl,
        MapResolver {
            clips: [("a", a), ("b", b), ("c", c)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            failing: Default::default(),
            calls: Default::default(),
            delays: Default::default(),
        },
        &out,
    );
    let (p, resolver) = (run.playout, run.resolver);

    // Sample the status while on air: item ids, indexes and progress are reported.
    let mut seen: Vec<(String, usize)> = vec![];
    let mut max_progress = 0.0f64;
    let end = Instant::now() + Duration::from_secs(60);
    while !p.is_finished() {
        assert!(Instant::now() < end, "{:?}", p.status());
        if let Some(cur) = p.status().current {
            let key = (cur.item_id.clone().unwrap(), cur.playlist_index.unwrap());
            if !seen.contains(&key) {
                seen.push(key);
            }
            max_progress = max_progress.max(cur.progress().unwrap_or(0.0));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let st = p.wait();
    assert_eq!(
        seen,
        vec![("a".into(), 0), ("b".into(), 1), ("c".into(), 2)],
        "{st:?}"
    );
    assert!(max_progress > 0.5);
    assert_eq!(st.clips_completed, 3, "{st:?}");
    assert_eq!(
        st.clips_failed + st.items_skipped + st.segments_failed,
        0,
        "{st:?}"
    );
    assert_eq!(
        st.fill_video_frames, 0,
        "transitions must be gapless: {st:?}"
    );
    assert_eq!(st.underflows, 0, "{st:?}");
    let mut calls = resolver.calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(calls, vec!["a", "b", "c"]);

    let ts = analyze_ts(&out);
    assert_eq!(
        ts.video_pts.len(),
        expected_frames,
        "exact total frame count"
    );
    assert_continuous(&ts);
    let span = ts.video_pts.last().unwrap() - ts.video_pts[0];
    assert_eq!(span, (expected_frames as i64 - 1) * FRAME);
    // Item order on air.
    let started: Vec<_> = st
        .events
        .iter()
        .filter(|e| e.kind == EventKind::ClipStarted)
        .map(|e| e.item_id.clone().unwrap())
        .collect();
    assert_eq!(started, vec!["a", "b", "c"]);
}

#[test]
fn unresolvable_item_is_skipped_with_fallback_fill() {
    let _g = serial();
    let w = world();
    let pool = pool();
    let a = clip(
        "a",
        publish(&w.server, "a", &[&pool[0]], FLOW_BASE),
        FLOW_BASE,
        FLOW_BASE + 2 * SEC,
    );
    let c = clip(
        "c",
        publish(&w.server, "c", &[&pool[2]], FLOW_BASE + 300 * SEC),
        FLOW_BASE + 300 * SEC,
        FLOW_BASE + 302 * SEC,
    );
    let pl = playlist(&["a", "b", "c"], false);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let run = start_run(
        &w,
        &pl,
        MapResolver {
            clips: [("a", a), ("c", c)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            failing: ["b".to_string()].into(),
            calls: Default::default(),
            delays: Default::default(),
        },
        &out,
    );
    let (p, resolver) = (run.playout, run.resolver);
    wait_finished(&p, 60);
    let st = p.wait();
    assert_eq!(st.items_skipped, 1, "{st:?}");
    assert_eq!(st.clips_completed, 2, "{st:?}");
    assert_eq!(st.state, PlayState::Finished);
    // 400 ms fallback = exactly 10 frames of black, on the PTS grid.
    assert_eq!(st.fill_video_frames, 10, "{st:?}");
    let ev = st
        .events
        .iter()
        .find(|e| e.kind == EventKind::ItemSkipped)
        .expect("skip event");
    assert_eq!(ev.item_id.as_deref(), Some("b"));
    assert!(ev.message.contains("not found"), "{}", ev.message);
    // Slots are resolved ahead in parallel: the order of the calls is not defined.
    let mut calls = resolver.calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(calls, vec!["a", "b", "c"]);
    let ts = analyze_ts(&out);
    assert_eq!(ts.video_pts.len(), 50 + 10 + 50);
    assert_continuous(&ts);
}

#[test]
fn playlist_loops_with_continuous_timeline() {
    let _g = serial();
    let w = world();
    let pool = pool();
    let a = clip(
        "a",
        publish(&w.server, "a", &[&pool[0]], FLOW_BASE),
        FLOW_BASE,
        FLOW_BASE + SEC,
    );
    let b = clip(
        "b",
        publish(&w.server, "b", &[&pool[1]], FLOW_BASE + 100 * SEC),
        FLOW_BASE + 100 * SEC + 400_000_000,
        FLOW_BASE + 101 * SEC + 600_000_000,
    );
    let pl = playlist(&["a", "b"], true);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let run = start_run(
        &w,
        &pl,
        MapResolver {
            clips: [("a", a), ("b", b)]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            failing: Default::default(),
            calls: Default::default(),
            delays: Default::default(),
        },
        &out,
    );
    let (p, resolver) = (run.playout, run.resolver);
    let end = Instant::now() + Duration::from_secs(60);
    while p.status().clips_completed < 5 {
        assert!(Instant::now() < end, "{:?}", p.status());
        std::thread::sleep(Duration::from_millis(100));
    }
    p.stop();
    let st = p.wait();
    assert!(
        st.clips_started >= 5 && st.clips_failed + st.items_skipped == 0,
        "{st:?}"
    );
    assert_eq!(
        st.fill_video_frames, 0,
        "loop points must be gapless: {st:?}"
    );
    let mut calls = resolver.calls.lock().unwrap().clone();
    assert!(calls.len() >= 5, "{calls:?}");
    calls.truncate(4);
    calls.sort();
    assert_eq!(calls, ["a", "a", "b", "b"]);
    let ts = analyze_ts(&out);
    assert_continuous(&ts);
    // Whole iterations are 25 + 30 frames; the cut at stop is the only partial one.
    assert!(
        ts.video_pts.len() >= 25 + 30 + 25 + 30 + 25,
        "{}",
        ts.video_pts.len()
    );
}

// ---------------------------------------------------------------------------------
// ffmpeg-made segments (as the QA mock TAMS serves them)
// ---------------------------------------------------------------------------------

/// Makes `n` 2 s MPEG-TS segments the way tests/mock_tams/segmenter.py does:
/// `ffmpeg -c copy -f segment -segment_format mpegts -reset_timestamps 0` of an H.264/AAC
/// clip, so segment k carries the clip's own PTS (about 1.4 s + 2k s) and PCR.
/// Returns None when ffmpeg is not installed.
fn ffmpeg_segments(dir: &Path, n: usize) -> Option<Vec<Seg>> {
    init();
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("ffmpeg not installed: skipping");
        return None;
    }
    let clip = dir.join("clip.mkv");
    let secs = 2 * n as u32;
    let desc = format!(
        "videotestsrc num-buffers={} pattern=ball ! video/x-raw,width=1280,height=720,framerate=25/1,format=I420 \
         ! x264enc tune=zerolatency speed-preset=ultrafast key-int-max=25 bframes=0 bitrate=3000 \
         ! video/x-h264,profile=main ! h264parse ! mux. \
         audiotestsrc num-buffers={} samplesperbuffer=1024 ! audio/x-raw,rate=48000,channels=2 \
         ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! mux. \
         mp4mux name=mux ! filesink location={}",
        secs * 25,
        secs * 48000 / 1024,
        clip.display()
    );
    let p = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    run_to_eos(&p);
    let ok = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&clip)
        .args([
            "-map", "0:v:0", "-map", "0:a:0", "-c", "copy", "-f", "segment",
        ])
        .args(["-segment_time", "2", "-segment_format", "mpegts"])
        .args(["-segment_list_type", "flat", "-reset_timestamps", "0"])
        .arg(dir.join("seg_%04d.ts"))
        .status()
        .unwrap()
        .success();
    assert!(ok, "ffmpeg segmenting failed");
    Some(
        (0..n)
            .map(|i| {
                let path = dir.join(format!("seg_{i:04}.ts"));
                let (_, frames) = reference_decode(&path);
                let bytes = std::fs::read(&path).unwrap();
                Seg {
                    first_pts: scan_ts_pts(&bytes).video_min.unwrap(),
                    bytes: Arc::new(bytes),
                    frames,
                }
            })
            .collect(),
    )
}

#[test]
fn ffmpeg_segmented_ts_plays_exactly() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let Some(segs) = ffmpeg_segments(dir.path(), 4) else {
        return;
    };
    let server = TestServer::start();
    let refs: Vec<&Seg> = segs.iter().collect();
    let mut media = publish(&server, "x", &refs, FLOW_BASE);
    // TAMS reports the used part of each object (object_timerange): the 2 s from its first
    // video frame.
    for (m, s) in media.iter_mut().zip(&segs) {
        m.object_range_ns = Some((s.first_pts, s.first_pts + 2 * SEC));
    }
    let n: Vec<usize> = segs.iter().map(|s| s.frames.len()).collect();
    assert_eq!(n, vec![50; 4], "segment frame counts");
    let c = clip(
        "x",
        media,
        FLOW_BASE + 480_000_000,
        FLOW_BASE + 6_200_000_000,
    );
    let status = StatusHandle::default();
    let t = Instant::now();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    let all: Vec<u64> = segs.iter().flat_map(|s| s.frames.clone()).collect();
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    assert_eq!(got, all[12..155], "{:?}", status.snapshot());
    assert_eq!(d.audio_samples, 274_560); // 5.72 s
    let st = status.snapshot();
    assert_eq!(st.segments_failed + st.fill_video_frames, 0, "{st:?}");
    assert!(t.elapsed() < Duration::from_secs(15));
}

/// GStreamer's tsdemux rebases timestamps; the object (container) PTS that ts_offset refers
/// to must be recovered from the packets.
#[test]
fn container_pts_is_read_from_ts_packets() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let Some(segs) = ffmpeg_segments(dir.path(), 2) else {
        return;
    };
    // ffmpeg cuts at 2 s with its 1.4 s initial offset: 1.4 s, 3.4 s.
    assert_eq!(segs[0].first_pts, 1_400_000_000);
    assert_eq!(segs[1].first_pts, 3_400_000_000);
    let t = scan_ts_pts(&segs[1].bytes);
    assert_eq!(t.audio_min, Some(3_405_333_333));
    // ... while tsdemux reports a PCR-rebased PTS (0.7 s for every segment).
    let p = dir.path().join("seg_0001.ts");
    assert_ne!(reference_decode(&p).0, segs[1].first_pts);
}

#[test]
fn expired_presigned_urls_are_refreshed_through_the_resolver() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool()[..2].iter().collect();
    let fresh = publish(&server, "e", &segs, FLOW_BASE);
    // The listing handed out URLs that are already expired (403).
    let mut stale = fresh.clone();
    for (k, m) in stale.iter_mut().enumerate() {
        server.route(&format!("/old{k}.ts"), Route::Status(403));
        m.urls = vec![server.url(&format!("/old{k}.ts"))];
    }
    let c = clip("e", stale, FLOW_BASE, FLOW_BASE + 4 * SEC);
    let calls = Arc::new(std::sync::atomic::AtomicI32::new(0));
    let refresh: UrlRefresh = {
        let calls = calls.clone();
        Arc::new(move |seg| {
            calls.fetch_add(1, Ordering::AcqRel);
            fresh
                .iter()
                .find(|s| s.object_id == seg.object_id)
                .map(|s| s.urls.clone())
        })
    };
    let status = StatusHandle::default();
    let dec = open_clip_with(
        &c,
        &OpenCtx {
            format: ProgramFormat::default(),
            queues: QueueSizes::default(),
            status: status.clone(),
        },
        &fast_http(),
        Some(refresh),
    )
    .unwrap();
    let d = drain(&dec);
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    let st = status.snapshot();
    assert!(
        got == reference(2),
        "frames differ (got {}): calls={} status={st:?}",
        got.len(),
        calls.load(Ordering::Acquire)
    );
    assert_eq!(calls.load(Ordering::Acquire), 2);
    assert_eq!(st.segments_failed + st.fill_video_frames, 0, "{st:?}");
}

#[test]
fn segment_without_any_stream_fails_fast() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool()[..2].iter().collect();
    let media = publish(&server, "g", &segs, FLOW_BASE);
    server.route("/g/0.ts", Route::Body(Arc::new(vec![0x42; 50_000])));
    let c = clip("g", media, FLOW_BASE, FLOW_BASE + 4 * SEC);
    let mut cfg = fast_http();
    cfg.stall_timeout = Duration::from_secs(60); // only the no-stream limit may apply
    let status = StatusHandle::default();
    let t = Instant::now();
    let dec = open(&c, &cfg, &status).unwrap();
    let d = drain(&dec);
    assert_eq!(d.frames.len(), 100);
    assert_eq!(status.snapshot().segments_failed, 1);
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
}

/// 33-bit PTS wrap (S13): the first object's PTS crosses 2^33 two seconds in, the second lies
/// entirely after the wrap (small PTS) while the flow timeline continues. The clip must still
/// have every frame of both objects exactly once, in order, without fill.
#[test]
fn pts_wrap_inside_and_after_an_object_plays_exactly() {
    init();
    let _g = serial();
    let dir = tempfile::tempdir().unwrap();
    const WRAP_NS: i64 = 95_443_717_688_889;
    // Find the muxer's own PTS offset empirically: generate at base 0 and read it.
    let probe = gen_segment(dir.path(), "probe.ts", "snow", 0);
    let mux_off = probe.first_pts;
    // Segment 0 starts 1 s before the wrap, segment 1 right after it (2 s each).
    let s0 = gen_segment(dir.path(), "w0.ts", "snow", WRAP_NS - mux_off - SEC);
    let s1 = gen_segment(dir.path(), "w1.ts", "ball", WRAP_NS - mux_off + SEC);
    // Unwrapped scan: the object that crosses reports its pre-wrap start.
    assert!((scan_ts_pts(&s0.bytes).video_min.unwrap() - (WRAP_NS - SEC)).abs() < 1_000_000);
    // Object 1 is entirely after the wrap.
    assert!(scan_ts_pts(&s1.bytes).video_min.unwrap() < 10 * SEC);

    let server = TestServer::start();
    let start0 = scan_ts_pts(&s0.bytes).video_min.unwrap();
    let mut media = vec![];
    for (k, s) in [&s0, &s1].into_iter().enumerate() {
        let path = format!("/wrap/{k}.ts");
        server.route(&path, Route::Body(s.bytes.clone()));
        let st = start0 + k as i64 * 2 * SEC;
        media.push(MediaSegment {
            object_id: format!("wrap-{k}"),
            urls: vec![server.url(&path)],
            start_ns: st,
            end_ns: st + 2 * SEC,
            ts_offset_ns: 0, // gateway 0.3.0: PTS is on the flow timeline
            object_range_ns: None,
        });
    }
    let c = clip("wrap", media, start0, start0 + 4 * SEC);
    let status = StatusHandle::default();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    assert_eq!(d.frames.len(), 100);
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    let want: Vec<u64> = s0.frames.iter().chain(&s1.frames).copied().collect();
    assert_eq!(got, want);
    assert_eq!(d.audio_samples, 192_000);
    let st = status.snapshot();
    assert_eq!(st.fill_video_frames + st.segments_failed, 0, "{st:?}");
}

/// Objects whose PTS are not on the flow timeline and whose `ts_offset` is missing (0): the
/// offset is derived from the segment start, so every frame plays exactly once without fill.
#[test]
fn missing_ts_offset_is_derived_from_the_segment_start() {
    init();
    let dir = tempfile::tempdir().unwrap();
    // Object 0: PTS base one hour after its flow position. Object 1: pool segment (PTS ~10 s).
    let far = gen_segment(dir.path(), "far.ts", "ball", FLOW_BASE + 3_600 * SEC);
    assert!((far.first_pts - FLOW_BASE).abs() > 3_000 * SEC);
    let near = &pool()[1];
    let server = TestServer::start();
    let mut media = publish(&server, "nots", &[&far, near], FLOW_BASE);
    for m in &mut media {
        m.ts_offset_ns = 0; // TAMS segment without ts_offset
    }
    let c = clip("nots", media, FLOW_BASE, FLOW_BASE + 4 * SEC);
    let status = StatusHandle::default();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    assert_eq!(d.frames.len(), 100);
    let got: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    let want: Vec<u64> = far.frames.iter().chain(&near.frames).copied().collect();
    assert_eq!(got, want);
    assert_eq!(d.audio_samples, 192_000);
    let st = status.snapshot();
    assert_eq!(st.segments_failed + st.fill_video_frames, 0, "{st:?}");
}

/// An explicit `ts_offset` that places the media outside the clip window is honoured (not
/// re-derived): the segment fails with a reason naming the timestamps, not as undecodable.
#[test]
fn media_outside_the_window_fails_with_a_timestamp_reason() {
    init();
    let server = TestServer::start();
    let segs: Vec<&Seg> = pool()[..2].iter().collect();
    let mut media = publish(&server, "off", &segs, FLOW_BASE);
    media[0].ts_offset_ns += 100 * SEC;
    let c = clip("off", media, FLOW_BASE, FLOW_BASE + 4 * SEC);
    let status = StatusHandle::default();
    let dec = open(&c, &fast_http(), &status).unwrap();
    let d = drain(&dec);
    assert_eq!(d.frames.len(), 100);
    assert_eq!(d.audio_samples, 192_000);
    let hashes: Vec<u64> = d.frames.iter().map(frame_hash).collect();
    assert_eq!(hashes[50..], pool()[1].frames[..]);
    let st = status.snapshot();
    assert_eq!(st.segments_failed, 1, "{st:?}");
    assert_eq!(st.fill_video_frames, 50, "{st:?}");
    let err = st.last_error.clone().unwrap_or_default();
    assert!(
        err.contains("decoded media lies outside the clip window"),
        "{err}"
    );
    assert!(!err.contains("no decodable media"), "{err}");
}

// ---------------------------------------------------------------------------------
// Scheduler driver: take, cut, edits (M3a)
// ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Look {
    Black,
    Snow,
    White,
}

/// Decodes the produced TS and classifies every frame by mean luma. Returns (pts, look).
fn looks(path: &Path) -> Vec<(i64, Look)> {
    let desc = format!(
        "filesrc location={} ! tsdemux ! h264parse ! avdec_h264 ! videoconvert \
         ! video/x-raw,format=GRAY8 ! appsink name=s sync=false",
        path.display()
    );
    let p = gst::parse::launch(&desc)
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
    let got: Arc<Mutex<Vec<(i64, Look)>>> = Default::default();
    let sink = p
        .by_name("s")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();
    let g = got.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buf = sample.buffer().unwrap();
                let map = buf.map_readable().unwrap();
                let d = map.as_slice();
                let mean = d.iter().step_by(97).map(|b| *b as u64).sum::<u64>()
                    / d.iter().step_by(97).count().max(1) as u64;
                let look = if mean < 50 {
                    Look::Black
                } else if mean < 180 {
                    Look::Snow
                } else {
                    Look::White
                };
                g.lock()
                    .unwrap()
                    .push((buf.pts().unwrap().nseconds() as i64, look));
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    run_to_eos(&p);
    let v = got.lock().unwrap().clone();
    v
}

/// Indexes of the frames where the look changes, with the new look.
fn changes(v: &[(i64, Look)]) -> Vec<(usize, Look)> {
    v.windows(2)
        .enumerate()
        .filter(|(_, w)| w[0].1 != w[1].1)
        .map(|(i, w)| (i + 1, w[1].1))
        .collect()
}

fn white_seg() -> &'static Seg {
    static W: OnceLock<Seg> = OnceLock::new();
    W.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        gen_segment(dir.path(), "white.ts", "white", 0)
    })
}

fn publish_n(
    server: &TestServer,
    item: &str,
    seg: &Seg,
    n: usize,
    flow_base: i64,
) -> Vec<MediaSegment> {
    publish(server, item, &vec![seg; n], flow_base)
}

/// Item `id` of `secs` seconds (multiple of 2) built from one repeated segment.
fn seg_clip(w: &World, id: &str, seg: &Seg, secs: i64, base: i64) -> ResolvedClip {
    clip(
        id,
        publish_n(&w.server, id, seg, (secs / 2) as usize, base),
        base,
        base + secs * SEC,
    )
}

fn resolver_of(clips: Vec<ResolvedClip>, delays: &[(&str, u64)]) -> MapResolver {
    MapResolver {
        clips: clips.into_iter().map(|c| (c.item_id.clone(), c)).collect(),
        failing: Default::default(),
        calls: Default::default(),
        delays: delays
            .iter()
            .map(|(k, v)| (k.to_string(), Duration::from_millis(*v)))
            .collect(),
    }
}

fn item_started_ns(ctl: &PlayoutController, id: &str) -> Option<i64> {
    ctl.events_since(0)
        .iter()
        .find(|e| e.kind == "item_started" && e.item_id.as_deref() == Some(id))
        .map(|e| e.at_ns)
}

fn wait_for(secs: u64, what: &str, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn cfg_short() -> SchedulerConfig {
    SchedulerConfig {
        preroll_lead_ns: 2 * SEC,
        horizon: playout_core::edit::FrozenHorizon {
            duration_ns: 3 * SEC,
        },
        ..SchedulerConfig::default()
    }
}

fn start_run_cfg(
    w: &World,
    pl: &Playlist,
    r: MapResolver,
    out: &Path,
    cfg: SchedulerConfig,
) -> Run {
    let resolver = Arc::new(r);
    let playout = Playout::start_commanded(engine_cfg(out)).unwrap();
    let (driver, ctl) = SchedulerDriver::start_with(
        &playout,
        cfg,
        pl.clone(),
        resolver.clone(),
        w.rt.handle().clone(),
        DriverConfig {
            segment: fast_http(),
            ..DriverConfig::default()
        },
    )
    .unwrap();
    Run {
        playout,
        _driver: driver,
        ctl,
        resolver,
    }
}

/// Cut and take of a pre-rolled item land on the announced frame, within the latency budget, and the
/// output stays one continuous grid (no gap, no repeated frame).
#[test]
fn cut_and_take_land_on_the_announced_frame() {
    let _g = serial();
    let w = world();
    let snow = &pool()[0];
    let white = white_seg();
    // A (snow 8 s), B (white 4 s), C (snow 4 s), D (white 4 s): all pre-rolled from the start window.
    let a = seg_clip(&w, "a", snow, 8, FLOW_BASE);
    let b = seg_clip(&w, "b", white, 4, FLOW_BASE + 100 * SEC);
    let c = seg_clip(&w, "c", snow, 4, FLOW_BASE + 200 * SEC);
    let d = seg_clip(&w, "d", white, 4, FLOW_BASE + 300 * SEC);
    let pl = playlist(&["a", "b", "c", "d"], false);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let cfg = SchedulerConfig {
        max_lookahead: 3,
        ..SchedulerConfig::default()
    };
    let run = start_run_cfg(&w, &pl, resolver_of(vec![a, b, c, d], &[]), &out, cfg);
    let ctl = run.ctl.clone();
    wait_for(20, "a on air", || item_started_ns(&ctl, "a").is_some());
    let t0 = item_started_ns(&ctl, "a").unwrap();
    wait_for(20, "a position 2 s", || ctl.view().now_ns >= t0 + 2 * SEC);
    // Cut a -> b.
    let before = ctl.view().now_ns;
    let rev = ctl.playlist().revision;
    let r = run.resolver.clone();
    let cut = w.rt.block_on(ctl.cut(Some(rev))).unwrap();
    let cut_at = cut
        .expected_at_ns
        .expect("cut of a pre-rolled item knows its time");
    assert!(
        cut_at - before <= 500_000_000,
        "cut latency {} ms",
        (cut_at - before) / 1_000_000
    );
    assert_eq!(cut_at % FRAME, 0, "frame aligned");
    // Wait until b is on air for 1 s, then take d (skipping c).
    wait_for(20, "b started", || item_started_ns(&ctl, "b").is_some());
    let b_start = item_started_ns(&ctl, "b").unwrap();
    assert!(
        (b_start - cut_at).abs() <= FRAME,
        "b started {b_start}, announced {cut_at}"
    );
    wait_for(20, "b 1 s", || ctl.view().now_ns >= b_start + SEC);
    // d enters the pre-roll window when b goes on air; a take is only warm once it is open.
    wait_for(20, "d ready", || {
        ctl.events_since(0)
            .iter()
            .any(|e| e.kind == "item_ready" && e.item_id.as_deref() == Some("d"))
    });
    let take = w.rt.block_on(ctl.take("d", Some(rev))).unwrap();
    let take_at = take.expected_at_ns.expect("warm take knows its time");
    wait_for(30, "finished", || run.playout.is_finished());
    let _ = r;
    let looks = looks(&out);
    let t_of = |frame: usize| t0 + frame as i64 * FRAME;
    let ch = changes(&looks);
    // snow -> white (cut), white -> white (take of d: same look, so not visible) ...
    assert_eq!(ch.first().map(|c| c.1), Some(Look::White), "{ch:?}");
    let first = ch[0].0;
    assert!(
        (t_of(first) - cut_at).abs() <= FRAME,
        "cut seen at {} announced {cut_at}",
        t_of(first)
    );
    // The whole output is one continuous grid.
    for w in looks.windows(2) {
        assert_eq!(w[1].0 - w[0].0, FRAME, "PTS gap at {}", w[0].0);
    }
    // a: 2 s + latency, b: from cut until take (c skipped, d plays 4 s): total frames = cut frame + 1 s of b
    // + whatever up to take + 4 s of d.
    let total = looks.len() as i64;
    let expect = (take_at - t0) / FRAME + 100;
    assert!(
        (total - expect).abs() <= 1,
        "total {total} frames, expected {expect}"
    );
    assert!(
        looks.iter().all(|l| l.1 != Look::Black),
        "no fill expected for pre-rolled items"
    );
    let ev = ctl.events_since(0);
    assert!(ev
        .iter()
        .any(|e| e.kind == "item_skipped" && e.item_id.as_deref() == Some("c")));
}

/// A take of an item that is not pre-rolled and resolves slowly: the on-air item plays on until the
/// take timeout, then black/silence fills until the item is ready; the output never stops.
#[test]
fn cold_take_fills_with_black_until_ready() {
    let _g = serial();
    let w = world();
    let snow = &pool()[0];
    let white = white_seg();
    let a = seg_clip(&w, "a", snow, 10, FLOW_BASE);
    let b = seg_clip(&w, "b", snow, 2, FLOW_BASE + 100 * SEC);
    let c = seg_clip(&w, "c", snow, 2, FLOW_BASE + 200 * SEC);
    let d = seg_clip(&w, "d", white, 2, FLOW_BASE + 300 * SEC);
    let pl = playlist(&["a", "b", "c", "d"], false);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let cfg = SchedulerConfig {
        take_timeout_ns: SEC,
        ..SchedulerConfig::default()
    };
    // d resolves in 2.5 s: more than the 1 s take timeout.
    let run = start_run_cfg(
        &w,
        &pl,
        resolver_of(vec![a, b, c, d], &[("d", 2_500)]),
        &out,
        cfg,
    );
    let ctl = run.ctl.clone();
    wait_for(20, "a on air", || item_started_ns(&ctl, "a").is_some());
    let t0 = item_started_ns(&ctl, "a").unwrap();
    wait_for(20, "a 1 s", || ctl.view().now_ns >= t0 + SEC);
    let rev = ctl.playlist().revision;
    let take = w.rt.block_on(ctl.take("d", Some(rev))).unwrap();
    assert_eq!(
        take.expected_at_ns, None,
        "cold take: start unknown at request time"
    );
    wait_for(30, "finished", || run.playout.is_finished());
    let ev = ctl.events_since(0);
    assert!(ev.iter().any(|e| e.kind == "take_timed_out"), "{ev:?}");
    let looks = looks(&out);
    for w in looks.windows(2) {
        assert_eq!(w[1].0 - w[0].0, FRAME, "output must stay continuous");
    }
    let ch = changes(&looks);
    // snow -> black (timeout) -> white (d ready).
    let seq: Vec<Look> = ch.iter().map(|c| c.1).collect();
    assert_eq!(seq, vec![Look::Black, Look::White], "{ch:?}");
    let black_frames = (ch[1].0 - ch[0].0) as i64;
    assert!(
        (black_frames * FRAME - 1_500_000_000).abs() < 600_000_000,
        "~1.5 s of black expected, got {} frames",
        black_frames
    );
    let white_frames = looks.len() - ch[1].0;
    assert_eq!(white_frames, 50, "d plays its full 2 s");
    assert!(run.playout.status().fill_video_frames >= black_frames as u64);
}

/// Edits: before the horizon they apply; inside it they are rejected, with a stale revision too.
#[test]
fn edits_before_and_inside_the_horizon() {
    use playout_core::edit::{EditOp, EditRejection, EditRequest};
    let _g = serial();
    let w = world();
    let snow = &pool()[0];
    let white = white_seg();
    let a = seg_clip(&w, "a", snow, 8, FLOW_BASE);
    let b = seg_clip(&w, "b", snow, 2, FLOW_BASE + 100 * SEC);
    let b2 = seg_clip(&w, "b2", white, 2, FLOW_BASE + 200 * SEC);
    let pl = playlist(&["a", "b"], false);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let run = start_run_cfg(&w, &pl, resolver_of(vec![a, b, b2], &[]), &out, cfg_short());
    let ctl = run.ctl.clone();
    wait_for(20, "a on air", || item_started_ns(&ctl, "a").is_some());
    let t0 = item_started_ns(&ctl, "a").unwrap();
    wait_for(20, "t0+1 s", || ctl.view().now_ns >= t0 + SEC);
    let mut b2_item = pl.items[1].clone();
    b2_item.id = "b2".into();
    let edit = |rev: Option<u64>, item_id: &str, item: PlaylistItem| EditRequest {
        if_match: rev,
        take: false,
        op: EditOp::ReplaceItem {
            item_id: item_id.into(),
            item,
        },
    };
    // Stale revision.
    let e =
        w.rt.block_on(ctl.edit(edit(Some(7), "b", b2_item.clone())))
            .unwrap_err();
    assert!(
        matches!(
            e,
            ControlError::Rejected(EditRejection::RevisionMismatch { current: 0 })
        ),
        "{e:?}"
    );
    // Before the horizon: applied, revision 2, pre-flight unknown (default resolver) = unverified.
    let ok =
        w.rt.block_on(ctl.edit(edit(Some(0), "b", b2_item.clone())))
            .unwrap();
    assert_eq!(ok.revision, 1);
    assert_eq!(ok.unverified_items, vec!["b2"]);
    assert_eq!(ctl.playlist().items[1].id, "b2");
    assert_eq!(ctl.playlist().revision, 1);
    // Inside the horizon (b2 starts at 8 s, horizon 3 s): rejected, nothing changes.
    wait_for(20, "t0+6 s", || ctl.view().now_ns >= t0 + 6 * SEC);
    let mut b3 = b2_item.clone();
    b3.id = "b3".into();
    let e =
        w.rt.block_on(ctl.edit(edit(Some(1), "b2", b3)))
            .unwrap_err();
    match e {
        ControlError::Rejected(EditRejection::TouchesFrozenItems { item_ids, .. }) => {
            assert_eq!(item_ids, vec!["b2"])
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(ctl.playlist().revision, 1);
    wait_for(30, "finished", || run.playout.is_finished());
    // Output: a (200 frames snow) then b2 (white, 50 frames), gapless.
    let looks = looks(&out);
    assert_eq!(looks.len(), 250);
    let ch = changes(&looks);
    assert_eq!(ch, vec![(200, Look::White)], "{ch:?}");
    for w in looks.windows(2) {
        assert_eq!(w[1].0 - w[0].0, FRAME);
    }
    assert_eq!(item_started_ns(&ctl, "b2").unwrap() - t0, 8 * SEC);
    // The recorded event log replays to the same decisions (incident replay).
    let dec = playout_core::scheduler::replay(pl, cfg_short(), &ctl.event_log()).unwrap();
    use playout_core::scheduler::Decision;
    assert_eq!(
        dec.iter()
            .filter(|d| matches!(d, Decision::EditApplied { .. }))
            .count(),
        1
    );
    assert_eq!(
        dec.iter()
            .filter(|d| matches!(d, Decision::EditRejected { .. }))
            .count(),
        2
    );
    assert!(dec
        .iter()
        .any(|d| matches!(d, Decision::ItemStarted { slot, .. } if slot.item_id == "b2")));
}

// ---- M3b: live items ------------------------------------------------------------------

/// A growing flow: segment k (2 s each) appears once `head` has passed its end. `head` follows the
/// wall clock from the first request (plus `lead_ns` already available), except while `frozen` is
/// set. A window request returns the segments that overlap it and exist.
struct LiveResolver {
    segs: Vec<MediaSegment>,
    t0: Mutex<Option<Instant>>,
    lead_ns: i64,
    /// The head stops here while set (starvation).
    stall_at: Mutex<Option<i64>>,
    calls: Mutex<Vec<playout_core::WindowRequest>>,
}

impl LiveResolver {
    fn head(&self, flow_base: i64) -> i64 {
        let mut t0 = self.t0.lock().unwrap();
        let t0 = *t0.get_or_insert_with(Instant::now);
        let h = flow_base + self.lead_ns + t0.elapsed().as_nanos() as i64;
        match *self.stall_at.lock().unwrap() {
            Some(s) => h.min(s),
            None => h,
        }
    }
}

impl ClipResolver for LiveResolver {
    async fn resolve(&self, item: &PlaylistItem) -> Result<ResolvedClip, ResolveError> {
        Err(ResolveError::NotFound(item.id.clone()))
    }

    async fn resolve_window(
        &self,
        _item: &PlaylistItem,
        req: &playout_core::WindowRequest,
    ) -> Result<playout_core::ResolvedWindow, ResolveError> {
        self.calls.lock().unwrap().push(req.clone());
        if req.after_ns.is_some() && req.wait_ms > 0 {
            tokio::time::sleep(Duration::from_millis(req.wait_ms.min(300))).await;
        }
        let head = self.head(FLOW_BASE);
        let segments: Vec<MediaSegment> = self
            .segs
            .iter()
            .filter(|s| {
                s.end_ns <= head
                    && s.end_ns > req.from_ns
                    && s.start_ns < req.to_ns.max(req.from_ns + 1)
            })
            .cloned()
            .collect();
        Ok(playout_core::ResolvedWindow {
            format: format_720p(),
            segments,
            covered_to_ns: req.to_ns.min(head),
            head_ns: Some(head),
            ended: false,
        })
    }
}

/// An open-ended live item plays segments at their flow time: look sequence snow, white, snow, white
/// every 2 s from the item start, the program never carries fill, and a bounded item follows exactly.
#[test]
fn live_item_plays_the_flow_at_its_anchor() {
    let _g = serial();
    let w = world();
    let snow = &pool()[0];
    let white = white_seg();
    let segs = publish(
        &w.server,
        "live",
        &[snow, white, snow, white, snow, white],
        FLOW_BASE,
    );
    let resolver = Arc::new(LiveResolver {
        segs,
        t0: Mutex::new(None),
        lead_ns: 4 * SEC,
        stall_at: Mutex::new(None),
        calls: Mutex::new(vec![]),
    });
    let pl = Playlist::from_json(&format!(
        r#"{{"id":"pl","loop":false,"items":[{{"id":"live","duration_ms":10000,"tams":{{"store":"http://unused","flow_id":"11111111-1111-4111-8111-111111111111","timerange":"[{}:0_"}}}}]}}"#,
        FLOW_BASE / SEC
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let playout = Playout::start_commanded(engine_cfg(&out)).unwrap();
    let (driver, ctl) = SchedulerDriver::start_with(
        &playout,
        SchedulerConfig::default(),
        pl,
        resolver.clone(),
        w.rt.handle().clone(),
        DriverConfig {
            segment: fast_http(),
            ..DriverConfig::default()
        },
    )
    .unwrap();
    wait_for(40, "finished", || playout.is_finished());
    let t0 = item_started_ns(&ctl, "live").expect("live item started");
    let ev = ctl.events_since(0);
    drop(driver);
    let looks = looks(&out);
    let ch = changes(&looks);
    // 10 s = 250 frames; segment boundaries at frames 50, 100, 150, 200 (white, snow, white, snow).
    let n = looks.len() as i64;
    assert!((n - 250).abs() <= 2, "{n} frames");
    let expect = [
        (50usize, Look::White),
        (100, Look::Snow),
        (150, Look::White),
        (200, Look::Snow),
    ];
    // Skip an initial black lead-in (the clip may start cold) by anchoring on the first non-black frame.
    let first = looks.iter().position(|l| l.1 != Look::Black).unwrap_or(0);
    assert!(first <= 3, "cold start took {first} frames");
    let rel: Vec<(i64, Look)> = ch
        .iter()
        .map(|(i, l)| (*i as i64 - first as i64, *l))
        .collect();
    assert_eq!(rel.len(), expect.len(), "{rel:?}");
    for ((i, l), (ei, el)) in rel.iter().zip(expect) {
        assert_eq!(*l, el);
        assert!(
            (*i - ei as i64).abs() <= 1,
            "change at {i}, expected {ei}: {rel:?}"
        );
    }
    assert!(
        ev.iter().any(|e| e.kind == "resolve_window"),
        "{:?}",
        ev.iter().map(|e| &e.kind).collect::<Vec<_>>()
    );
    let _ = t0;
}

/// The live flow stops delivering for a few seconds: the program fills with black meanwhile and, when
/// segments return, plays the flow at the position of the playhead (frames behind it are dropped), so
/// every frame after the gap shows what the flow had at that time and the grid stays continuous.
#[test]
fn live_starvation_fills_then_resumes_at_the_playhead() {
    let _g = serial();
    let w = world();
    let snow = &pool()[0];
    let white = white_seg();
    let segs = publish(
        &w.server,
        "live",
        &[snow, white, snow, white, snow, white],
        FLOW_BASE,
    );
    let resolver = Arc::new(LiveResolver {
        segs,
        t0: Mutex::new(None),
        lead_ns: 4 * SEC,
        stall_at: Mutex::new(Some(FLOW_BASE + 4 * SEC)),
        calls: Mutex::new(vec![]),
    });
    let pl = Playlist::from_json(&format!(
        r#"{{"id":"pl","loop":false,"items":[{{"id":"live","duration_ms":12000,"tams":{{"store":"http://unused","flow_id":"11111111-1111-4111-8111-111111111111","timerange":"[{}:0_"}}}}]}}"#,
        FLOW_BASE / SEC
    ))
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let playout = Playout::start_commanded(engine_cfg(&out)).unwrap();
    let (driver, ctl) = SchedulerDriver::start_with(
        &playout,
        SchedulerConfig::default(),
        pl,
        resolver.clone(),
        w.rt.handle().clone(),
        DriverConfig {
            segment: fast_http(),
            ..DriverConfig::default()
        },
    )
    .unwrap();
    wait_for(20, "live item started", || {
        item_started_ns(&ctl, "live").is_some()
    });
    let t0 = item_started_ns(&ctl, "live").unwrap();
    wait_for(30, "6 s in", || ctl.view().now_ns >= t0 + 6 * SEC);
    *resolver.stall_at.lock().unwrap() = None;
    wait_for(40, "finished", || playout.is_finished());
    let kinds: Vec<String> = ctl.events_since(0).iter().map(|e| e.kind.clone()).collect();
    drop(driver);
    assert!(kinds.iter().any(|k| k == "live_starved"), "{kinds:?}");
    assert!(
        kinds
            .iter()
            .any(|k| k == "live_resumed" || k == "live_resynced"),
        "{kinds:?}"
    );
    let looks = looks(&out);
    for w2 in looks.windows(2) {
        assert_eq!(w2[1].0 - w2[0].0, FRAME, "PTS gap at {}", w2[0].0);
    }
    let first = looks.iter().position(|l| l.1 != Look::Black).unwrap_or(0) as i64;
    let blacks = looks.iter().filter(|l| l.1 == Look::Black).count() as i64 - first;
    assert!(
        blacks >= 25,
        "expected a fill gap, got {blacks} black frames"
    );
    // Position-true after the gap: the segment pattern is snow, white, ... every 50 frames.
    let last_black = looks.iter().rposition(|l| l.1 == Look::Black).unwrap() as i64;
    let mut checked = 0;
    for (i, l) in looks.iter().enumerate() {
        let rel = i as i64 - first;
        if (i as i64) <= last_black + 2 || rel >= 290 {
            continue;
        }
        if (rel % 50) <= 2 || (rel % 50) >= 48 {
            continue; // boundary tolerance
        }
        let want = if (rel / 50) % 2 == 0 {
            Look::Snow
        } else {
            Look::White
        };
        assert_eq!(
            l.1, want,
            "frame {rel} after the gap shows the wrong flow position"
        );
        checked += 1;
    }
    assert!(checked > 40, "checked {checked}");
}

/// Regression (deployment defect): one undecodable first segment must only black/silence-fill
/// its own 2 s span; the following segments of the same clip still play and the clip does not
/// fail on its start timeout.
#[test]
fn undecodable_first_segment_does_not_kill_the_clip() {
    let _g = serial();
    let w = world();
    let pool = pool();
    let segs: Vec<&Seg> = (0..7).map(|i| &pool[i % 4]).collect();
    let media = publish(&w.server, "a", &segs, FLOW_BASE);
    w.server
        .route("/a/0.ts", Route::Body(Arc::new(vec![0x42; 50_000])));
    let a = clip("a", media, FLOW_BASE, FLOW_BASE + 14 * SEC);
    let pl = playlist(&["a"], false);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let run = start_run(
        &w,
        &pl,
        MapResolver {
            clips: [("a".to_string(), a)].into_iter().collect(),
            failing: Default::default(),
            calls: Default::default(),
            delays: Default::default(),
        },
        &out,
    );
    let p = run.playout;
    wait_finished(&p, 60);
    let st = p.wait();
    assert_eq!(st.clips_failed, 0, "{st:?}");
    assert_eq!(st.clips_completed, 1, "{st:?}");
    assert_eq!(st.segments_failed, 1, "{st:?}");
    assert_eq!(st.fill_video_frames, 50, "{st:?}");
    let ts = analyze_ts(&out);
    assert_eq!(ts.video_pts.len(), 350);
    assert_continuous(&ts);
}

/// Regression (deployment defect): an EMPTY playlist must still produce an output carrying
/// PAT/PMT, black video and silent audio from the start (nothing was sent before).
#[test]
fn empty_playlist_outputs_black_and_silence() {
    let _g = serial();
    let w = world();
    let pl = Playlist::from_json_allow_empty(r#"{"id":"pl","loop":false,"items":[]}"#).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.ts");
    let run = start_run_cfg(
        &w,
        &pl,
        MapResolver {
            clips: Default::default(),
            failing: Default::default(),
            calls: Default::default(),
            delays: Default::default(),
        },
        &out,
        SchedulerConfig {
            allow_idle: true,
            ..cfg_short()
        },
    );
    let p = run.playout;
    wait_for(20, "black frames on an empty playlist", || {
        p.status().fill_video_frames >= 75
    });
    let st = p.status();
    assert_eq!(st.output, OutputState::Up, "{st:?}");
    p.stop();
    let st = p.wait();
    assert_eq!(st.clips_failed + st.items_skipped, 0, "{st:?}");
    let ts = analyze_ts(&out);
    assert!(
        ts.video_pts.len() >= 50,
        "video frames: {}",
        ts.video_pts.len()
    );
    assert!(
        ts.audio_pts.len() >= 50,
        "audio frames: {}",
        ts.audio_pts.len()
    );
    assert_continuous(&ts);
}
