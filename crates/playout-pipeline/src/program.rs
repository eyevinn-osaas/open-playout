//! The persistent program pipeline (ADR 0001 §2):
//!
//! ```text
//! appsrc(video I420) -> x264enc (CBR) -> h264parse \
//!                                                    mpegtsmux (CBR, PCR) -> srtsink (caller)
//! appsrc(audio F32)  -> audioconvert -> avenc_aac -> aacparse /
//! ```
//!
//! The pipeline owns the output for the whole process lifetime. Clips never touch it
//! directly: the engine pushes re-stamped raw frames into the two appsrcs. A supervisor
//! thread watches the bus; errors are logged and the pipeline is restarted (with backoff)
//! instead of stopping the process.
//!
//! Extension points for later milestones (not implemented here): SCTE-35 goes on
//! `mpegtsmux` (`scte-35-pid`) plus a force-key-unit event on the video encoder (exact API
//! calls, measured accuracy and pitfalls: `crates/playout-pipeline/SPIKE-M3.md`); a WHEP
//! monitor branch tees off after the muxer.

use crate::cbr::{filler_nal, filler_run, CbrBucket, X264_VBV_INIT_PERMILLE};
use crate::format::ProgramFormat;
use crate::loudness::LoudnessHandle;
use crate::monitor::{MonitorConfig, MonitorHandle, MonitorTap};
use crate::srt::SrtConfig;
use crate::status::{OutputState, StatusHandle};
use anyhow::{anyhow, Context, Result};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_mpegts_sys as mpegts;
use gstreamer_video as gst_video;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Where the transport stream goes.
#[derive(Debug, Clone)]
pub enum Output {
    /// SRT caller towards an srt-splice block / receiver (the production output).
    Srt(SrtConfig),
    /// Write the TS to a file (tests and debugging only).
    File(PathBuf),
    /// Discard (tests).
    Null,
}

/// SCTE-35 output on the transport stream (`mpegtsmux scte-35-pid`). `None` in
/// [`ProgramConfig::scte35`] = no SCTE-35 PID in the PMT.
#[derive(Debug, Clone, Copy)]
pub struct Scte35Out {
    /// PID of the SCTE-35 sections.
    pub pid: u16,
    /// Heartbeat (`splice_null`) interval in ms, 0 = off. The muxer property is in 90 kHz ticks and
    /// defaults to 300 s, so it is always set explicitly.
    pub null_interval_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ProgramConfig {
    pub format: ProgramFormat,
    pub output: Output,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    /// Total multiplex bitrate (kbps); null packets pad up to it for CBR. Default:
    /// (video + audio) * 1.15, which leaves room for TS/PES overhead.
    pub mux_bitrate_kbps: Option<u32>,
    /// Maximum GOP length in seconds (x264 key-int-max).
    pub gop_seconds: u32,
    /// PCR interval in milliseconds (<= 100 per ETSI TR 101 290).
    pub pcr_interval_ms: u32,
    /// Encoder VBV buffer in ms (default 140: cpb = bitrate * 0.14 s = 560 kbit at 4000 kbit/s; x264enc
    /// derives vbv-maxrate = bitrate and bufsize from it and signals both in the SPS HRD). After a long
    /// black/silence fill the CBR buffer is full, so the first IDR of the next item could otherwise be
    /// delivered up to a whole buffer after its DTS (`tr.stc_dts`): measured 1000 ms -> 750 ms late,
    /// 250 -> 96 ms late, 200 -> 9 ms late, 140 -> on time. The first IDR after a fill needs ~570 kbit
    /// (S6b), so no value passes both `tr.stc_dts` and a strict `video.vbv_underflow` there.
    pub vbv_buf_ms: u32,
    /// x264 minimum QP. After a long black fill the rate control remembers near-empty frames and
    /// spends a huge IDR + P pair (570+ kbit, over the 560 kbit CPB and past its DTS); a QP floor keeps
    /// the first frames after a fill small (S6b: 20 -> IDR 227 kbit, `tr.stc_dts` margin 67 ms, CPB
    /// need 335 of 560 kbit; 10, the x264 default, fails both). Steady-state QP of 4 Mbit/s 720p is above it.
    pub qp_min: u32,
    /// x264 `speed-preset` of the program encode. Default from [`default_x264_preset`] (by pixel
    /// rate); `PLAYOUT_X264_PRESET` overrides it. An unknown name falls back to the default.
    pub x264_preset: String,
    /// Delay between (re)connect attempts of the output.
    pub reconnect_delay: Duration,
    /// SCTE-35 PID and heartbeat (None = off).
    pub scte35: Option<Scte35Out>,
    /// WHEP confidence monitor settings (M4).
    pub monitor: MonitorConfig,
}

impl ProgramConfig {
    pub fn new(format: ProgramFormat, output: Output) -> Self {
        Self {
            format,
            output,
            video_bitrate_kbps: 4000,
            audio_bitrate_kbps: 128,
            mux_bitrate_kbps: None,
            gop_seconds: 2,
            pcr_interval_ms: 40,
            // `PLAYOUT_VBV_BUF_MS` overrides the default (tuning / experiments).
            qp_min: std::env::var("PLAYOUT_QP_MIN")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(20),
            vbv_buf_ms: std::env::var("PLAYOUT_VBV_BUF_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(140),
            x264_preset: std::env::var("PLAYOUT_X264_PRESET")
                .ok()
                .filter(|p| X264_PRESETS.contains(&p.as_str()))
                .unwrap_or_else(|| default_x264_preset(&format).to_string()),
            reconnect_delay: Duration::from_secs(1),
            scte35: None,
            monitor: MonitorConfig::default(),
        }
    }

    pub fn effective_mux_bitrate_kbps(&self) -> u32 {
        self.mux_bitrate_kbps
            .unwrap_or((self.video_bitrate_kbps + self.audio_bitrate_kbps) * 115 / 100)
    }
}

struct Shared {
    /// Incremented each time the pipeline (re)enters PLAYING; the timeline restarts at 0.
    epoch: AtomicU64,
    playing: AtomicBool,
    shutdown: AtomicBool,
    eos: Mutex<bool>,
    eos_cv: Condvar,
}

pub struct ProgramPipeline {
    pipeline: gst::Pipeline,
    video: gst_app::AppSrc,
    audio: gst_app::AppSrc,
    video_count: InputCounter,
    audio_count: InputCounter,
    venc: gst::Element,
    /// Video sink pad of the muxer: SCTE-35 sections are sent here so they are ordered with the video.
    vmux_pad: Option<gst::Pad>,
    scte_pid: Option<u16>,
    format: ProgramFormat,
    monitor_tap: MonitorTap,
    monitor: MonitorHandle,
    loudness: LoudnessHandle,
    shared: Arc<Shared>,
    status: StatusHandle,
    supervisor: Mutex<Option<std::thread::JoinHandle<()>>>,
    reconnect_delay: Duration,
    /// After EOS reaches the sink, keep the SRT socket open this long so the receiver can
    /// still pull the tail (SRT delivers on its latency schedule).
    drain_grace: Duration,
}

/// Time bound of each program input `appsrc` (the engine runs [`crate::PlayoutConfig`]'s `lead`,
/// 500 ms by default, ahead of the clock). When the encoder falls behind real time the oldest
/// queued buffers are dropped (`leaky-type=downstream`) instead of the queue growing.
pub const INPUT_MAX_TIME: gst::ClockTime = gst::ClockTime::from_seconds(1);

/// Buffers dropped at the program inputs since the pipeline was built (see [`InputCounter`]).
/// x264 speed presets accepted by `PLAYOUT_X264_PRESET` (the x264enc `speed-preset` nicks).
pub const X264_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
];

/// Pixel rate (luma samples per second) above which the program encode uses `superfast`
/// instead of `veryfast`: 1920x1080 at 30 fps. Issue #10: at 1080p50 8 Mbit/s `veryfast`
/// encodes about 47 fps on one core (decode + monitor included), below real time, so the raw
/// input backlog grew until the process was killed; `superfast` reaches about 61 fps there.
pub const SUPERFAST_ABOVE_PIXEL_RATE: u64 = 1920 * 1080 * 30;

/// Default x264 preset for a format: `veryfast` up to 1080p30, `superfast` above (1080p50/60).
pub fn default_x264_preset(f: &ProgramFormat) -> &'static str {
    let pixels = u64::from(f.width) * u64::from(f.height);
    // pixels * fps > limit, with fps = num / den, in integers.
    if pixels * u64::from(f.fps_num) > SUPERFAST_ABOVE_PIXEL_RATE * u64::from(f.fps_den.max(1)) {
        "superfast"
    } else {
        "veryfast"
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputDrops {
    pub video_frames: u64,
    pub audio_chunks: u64,
}

/// Reads a `u64` property if the object has one by that name and type, `None` otherwise.
///
/// `ObjectExt::property` panics on a missing property; use this for properties that are not
/// present on every supported GStreamer version (the runtime image ships 1.26, the code
/// supports >= 1.20, local development uses 1.28).
pub(crate) fn u64_property(obj: &impl IsA<gst::glib::Object>, name: &str) -> Option<u64> {
    let pspec = obj.find_property(name)?;
    if pspec.value_type() != u64::static_type() {
        return None;
    }
    obj.property_value(name).get::<u64>().ok()
}

/// Counts buffers into and out of one program input `appsrc` and reports how many it dropped.
///
/// appsrc only has a `dropped` property from GStreamer 1.28; 1.26 (the runtime image) has none
/// and no signal for its `leaky-type=downstream` drops. There the count is derived from our
/// own bookkeeping: `pushed - current-level-buffers - out - 1`, where `out` is counted by a
/// pad probe on the appsrc src pad. The reads are ordered so that races only make the estimate
/// smaller, and the `- 1` covers the one buffer that can be between the queue and the probe,
/// so it never over-counts; it is a lower bound at most one buffer short, and it is kept
/// monotonic. Buffers discarded when the pipeline is reset (output restart) count as dropped,
/// which they are. Without `current-level-buffers` (< 1.20) it reports 0.
struct InputCounter {
    src: gst_app::AppSrc,
    /// appsrc has a native `dropped` counter (GStreamer >= 1.28); checked once at construction.
    native: bool,
    /// Buffers accepted by `push_buffer`.
    pushed: AtomicU64,
    /// Buffers that left the appsrc (counted on its src pad).
    out: Arc<AtomicU64>,
    /// Largest estimate reported so far (fallback path only).
    reported: AtomicU64,
}

impl InputCounter {
    fn new(src: &gst_app::AppSrc, allow_native: bool) -> Self {
        let out = Arc::new(AtomicU64::new(0));
        if let Some(pad) = src.static_pad("src") {
            let o = out.clone();
            let _ = pad.add_probe(
                gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    let n = match &info.data {
                        Some(gst::PadProbeData::BufferList(l)) => l.len() as u64,
                        _ => 1,
                    };
                    o.fetch_add(n, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                },
            );
        }
        let native = allow_native && u64_property(src, "dropped").is_some();
        Self {
            src: src.clone(),
            native,
            pushed: AtomicU64::new(0),
            out,
            reported: AtomicU64::new(0),
        }
    }

    fn push(&self, buf: gst::Buffer) -> Result<(), gst::FlowError> {
        let r = self.src.push_buffer(buf).map(|_| ());
        if r.is_ok() {
            self.pushed.fetch_add(1, Ordering::SeqCst);
        }
        r
    }

    fn out(&self) -> u64 {
        self.out.load(Ordering::SeqCst)
    }

    fn dropped(&self) -> u64 {
        if self.native {
            return u64_property(&self.src, "dropped").unwrap_or(0);
        }
        // Order matters: a buffer moving on between two reads is counted twice (never missed),
        // so the estimate can only come out low.
        let pushed = self.pushed.load(Ordering::SeqCst);
        let Some(level) = u64_property(&self.src, "current-level-buffers") else {
            return 0;
        };
        let out = self.out();
        let est = pushed.saturating_sub(level.saturating_add(out).saturating_add(1));
        self.reported.fetch_max(est, Ordering::SeqCst).max(est)
    }
}

fn make(factory: &str, name: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .with_context(|| format!("GStreamer element '{factory}' is not available"))
}

impl ProgramPipeline {
    pub fn new(cfg: &ProgramConfig, status: StatusHandle) -> Result<Self> {
        gst::init()?;
        crate::register_plugins()?;
        let f = cfg.format;
        let pipeline = gst::Pipeline::with_name("program");

        let mk_appsrc = |name: &str, caps: gst::Caps| -> Result<gst_app::AppSrc> {
            let src = make("appsrc", name)?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow!("appsrc downcast"))?;
            src.set_caps(Some(&caps));
            src.set_format(gst::Format::Time);
            src.set_is_live(true);
            src.set_do_timestamp(false);
            src.set_block(false);
            // Overload protection: drop oldest rather than grow without bound. The bound is
            // primarily time (independent of frame size; buffers carry PTS + duration so appsrc
            // can measure it), with the byte limit kept as a hard ceiling.
            // (Set as properties: the typed setters need the gstreamer-app `v1_20` feature.)
            src.set_property("max-time", INPUT_MAX_TIME.nseconds());
            src.set_max_bytes(256 * 1024 * 1024);
            src.set_property_from_str("leaky-type", "downstream");
            Ok(src)
        };
        let video = mk_appsrc("vsrc", f.video_caps())?;
        let audio = mk_appsrc("asrc", f.audio_caps())?;
        let video_count = InputCounter::new(&video, true);
        let audio_count = InputCounter::new(&audio, true);

        let key_int = (f.fps_num * cfg.gop_seconds / f.fps_den).max(1);
        let venc = make("x264enc", "venc")?;
        venc.set_property("bitrate", cfg.video_bitrate_kbps);
        venc.set_property_from_str("pass", "cbr");
        venc.set_property_from_str("tune", "zerolatency");
        // Only known nicks reach `set_property_from_str` (it panics on an unknown enum value).
        let preset = if X264_PRESETS.contains(&cfg.x264_preset.as_str()) {
            cfg.x264_preset.as_str()
        } else {
            default_x264_preset(&f)
        };
        tracing::info!(preset, format = %f, "program encoder x264 speed preset");
        venc.set_property_from_str("speed-preset", preset);
        venc.set_property("key-int-max", key_int);
        venc.set_property("bframes", 0u32);
        venc.set_property("byte-stream", true);
        venc.set_property("aud", true);
        // Small VBV buffer (see `ProgramConfig::vbv_buf_ms`) and HRD CBR signalling so the encoder
        // pads to the target rate.
        venc.set_property("vbv-buf-capacity", cfg.vbv_buf_ms.max(40));
        // NB: the x264enc `nal-hrd` element property overrides `option-string`, so HRD
        // must be set as a property (found by the quality gate, TR/H.264 Annex C).
        // The property exists from GStreamer 1.24; older versions take it in `option-string`
        // (`property()`/`set_property` on a missing property panics, see #36).
        if venc.find_property("nal-hrd").is_some() {
            venc.set_property_from_str("nal-hrd", "cbr");
            venc.set_property("option-string", "scenecut=0");
        } else {
            venc.set_property("option-string", "scenecut=0:nal-hrd=cbr");
        }
        venc.set_property("qp-min", cfg.qp_min.clamp(0, 51));

        let vparse = make("h264parse", "vparse")?;
        vparse.set_property("config-interval", -1i32); // SPS/PPS before every IDR
        let vcaps = make("capsfilter", "vcaps")?;
        vcaps.set_property(
            "caps",
            gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .build(),
        );

        // Loudness (ADR 0002): meter always on, gain at 1.0 and limiter off by default. Only
        // properties change at runtime; these links are never touched again.
        let aloud = make("ebur128level", crate::loudness::METER_NAME)?;
        aloud.set_property("post-messages", true);
        aloud.set_property("interval", gst::ClockTime::SECOND.nseconds());
        let avol = make("volume", crate::loudness::VOLUME_NAME)?;
        let loudness = LoudnessHandle::new(avol.clone(), status.clone(), f.channels, f.sample_rate);
        let aconv = make("audioconvert", "aconv")?;
        let aenc = make("avenc_aac", "aenc")?;
        aenc.set_property("bitrate", (cfg.audio_bitrate_kbps * 1000) as i32);
        let aparse = make("aacparse", "aparse")?;
        let acaps = make("capsfilter", "acaps")?;
        acaps.set_property(
            "caps",
            gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("stream-format", "adts")
                .build(),
        );

        let mux = make("mpegtsmux", "mux")?;
        mux.set_property("bitrate", cfg.effective_mux_bitrate_kbps() as u64 * 1000);
        mux.set_property("pcr-interval", cfg.pcr_interval_ms * 90);
        mux.set_property("pat-interval", 9000u32);
        mux.set_property("pmt-interval", 9000u32);
        // 7 TS packets (1316 bytes) per buffer: one SRT payload.
        mux.set_property("alignment", 7i32);
        mux.set_property("latency", 100_000_000u64);
        if let Some(sc) = cfg.scte35 {
            // SAFETY-free: plain GObject properties. Ticks are 90 kHz.
            mux.set_property("scte-35-pid", sc.pid as u32);
            mux.set_property("scte-35-null-interval", (sc.null_interval_ms * 90) as u32);
            unsafe { mpegts::gst_mpegts_initialize() };
        }

        // Decouples the muxer thread from the sink (SRT back-pressure) and satisfies the
        // sink's latency query.
        let outq = make("queue", "outq")?;
        outq.set_property("max-size-buffers", 0u32);
        outq.set_property("max-size-bytes", 0u32);
        outq.set_property("max-size-time", 1_000_000_000u64);
        // Live semantics: if the network cannot take the TS (peer down, reconnecting),
        // drop the oldest data instead of stalling the encoders and the timeline.
        outq.set_property_from_str("leaky", "downstream");

        let sink = match &cfg.output {
            Output::Srt(srt) => {
                let s = make("srtsink", "out")?;
                s.set_property_from_str("mode", "caller");
                s.set_property("uri", format!("srt://{}:{}", srt.host, srt.port));
                // The uri property resets mode on some versions; set mode again after it.
                s.set_property_from_str("mode", "caller");
                if let Some(id) = &srt.streamid {
                    s.set_property("streamid", id);
                }
                if let Some(p) = &srt.passphrase {
                    s.set_property("passphrase", p);
                }
                if let Some(l) = srt.latency_ms {
                    s.set_property("latency", l as i32);
                }
                s.set_property("async", false);
                s
            }
            Output::File(p) => {
                let s = make("filesink", "out")?;
                s.set_property("location", p.to_string_lossy().as_ref());
                s.set_property("async", false);
                s
            }
            Output::Null => {
                let s = make("fakesink", "out")?;
                s.set_property("sync", true);
                s.set_property("async", false);
                s
            }
        };

        pipeline.add_many([
            video.upcast_ref(),
            audio.upcast_ref(),
            &venc,
            &vparse,
            &vcaps,
            &aloud,
            &avol,
            &aconv,
            &aenc,
            &aparse,
            &acaps,
            &mux,
            &outq,
            &sink,
        ])?;
        gst::Element::link_many([video.upcast_ref(), &venc, &vparse, &vcaps, &mux])
            .context("linking video branch")?;
        gst::Element::link_many([
            audio.upcast_ref(),
            &aloud,
            &avol,
            &aconv,
            &aenc,
            &aparse,
            &acaps,
            &mux,
        ])
        .context("linking audio branch")?;
        gst::Element::link_many([&mux, &outq, &sink]).context("linking mux to sink")?;

        // Exact CBR (issue #29): keep the elementary stream inside the leaky bucket of the signalled HRD
        // (R = bitrate, B = bitrate * vbv-buf-capacity, initial fill = x264 vbv-init), see `crate::cbr`.
        // Filler is appended only when the bucket would overflow B, so the CPB refills after an IDR like
        // x264 intends; bytes x264 does not count (h264parse SPS/PPS before every IDR) are taken from
        // x264's own filler, which marks a full encoder bucket. Errors here never stop the output: a
        // buffer that cannot be rewritten is passed on unchanged.
        if let Some(pad) = vcaps.static_pad("src") {
            let rate_bps = u64::from(cfg.video_bitrate_kbps) * 1000;
            let cpb_bits = rate_bps * u64::from(cfg.vbv_buf_ms.max(40)) / 1000;
            let init_bits = cpb_bits * X264_VBV_INIT_PERMILLE / 1000;
            let bucket = Mutex::new(CbrBucket::new(
                rate_bps,
                cpb_bits,
                init_bits,
                f.frame_duration().nseconds(),
            ));
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data {
                    let mut b = bucket
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if b.arrive(buf.dts_or_pts().map(|t| t.nseconds())) {
                        tracing::debug!("cbr filler: bucket (re)started at {:?}", buf.dts_or_pts());
                    }
                    let mut size = buf.size();
                    let shrunk = buf.map_readable().ok().and_then(|map| {
                        let (from, len) = filler_run(map.as_slice())?;
                        let cut = b.shrink(size, len);
                        (cut > 0).then(|| {
                            let mut v = map.as_slice().to_vec();
                            v.drain(from..from + cut);
                            (v, cut)
                        })
                    });
                    if let Some((v, cut)) = shrunk {
                        let mut nb = gst::Buffer::from_mut_slice(v);
                        if let Some(dst) = nb.get_mut() {
                            if buf
                                .copy_into(
                                    dst,
                                    gst::BufferCopyFlags::FLAGS
                                        | gst::BufferCopyFlags::TIMESTAMPS
                                        | gst::BufferCopyFlags::META,
                                    ..,
                                )
                                .is_ok()
                            {
                                size -= cut;
                                *buf = nb;
                            }
                        }
                    }
                    let add = b.remove(size);
                    if add > 0 {
                        buf.make_mut()
                            .append_memory(gst::Memory::from_mut_slice(filler_nal(add)));
                    }
                }
                gst::PadProbeReturn::Ok
            });
        }
        let vmux_pad = vcaps.static_pad("src").and_then(|p| p.peer());
        let (monitor_tap, monitor) = crate::monitor::create(&cfg.monitor, &f);

        // Limiter and monitor audio tap after the normalizer (ADR 0002 §3, §6): the monitor
        // hears what goes into the encoder. Buffers are modified in place (same size, PTS,
        // duration, caps).
        if let Some(pad) = avol.static_pad("src") {
            let ld = loudness.clone();
            let tap = monitor_tap.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data {
                    ld.process_buffer(buf.make_mut());
                    tap.offer_audio(buf);
                }
                gst::PadProbeReturn::Ok
            });
        }
        Ok(Self {
            pipeline,
            video,
            audio,
            video_count,
            audio_count,
            venc: venc.clone(),
            vmux_pad,
            scte_pid: cfg.scte35.map(|c| c.pid),
            format: f,
            monitor_tap,
            monitor,
            loudness,
            shared: Arc::new(Shared {
                epoch: AtomicU64::new(0),
                playing: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
                eos: Mutex::new(false),
                eos_cv: Condvar::new(),
            }),
            status,
            supervisor: Mutex::new(None),
            reconnect_delay: cfg.reconnect_delay,
            drain_grace: match &cfg.output {
                Output::Srt(srt) => {
                    Duration::from_millis(srt.latency_ms.unwrap_or(125) as u64 * 2 + 300)
                }
                _ => Duration::ZERO,
            },
        })
    }

    pub fn format(&self) -> ProgramFormat {
        self.format
    }

    /// Starts the supervisor thread: brings the pipeline to PLAYING (retrying while the
    /// SRT peer is unreachable) and keeps it running across bus errors.
    pub fn start(&self) {
        let mut guard = self.supervisor.lock().unwrap();
        if guard.is_some() {
            return;
        }
        let pipeline = self.pipeline.clone();
        let shared = self.shared.clone();
        let status = self.status.clone();
        let delay = self.reconnect_delay;
        let loudness = self.loudness.clone();
        *guard = Some(
            std::thread::Builder::new()
                .name("program-supervisor".into())
                .spawn(move || supervise(pipeline, shared, status, loudness, delay))
                .expect("spawn supervisor"),
        );
    }

    /// True while the pipeline is PLAYING and accepting buffers.
    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Acquire)
    }

    /// Changes whenever the pipeline restarts; the running time then restarts from zero.
    pub fn epoch(&self) -> u64 {
        self.shared.epoch.load(Ordering::Acquire)
    }

    /// Pipeline running time (clock time minus base time), if PLAYING.
    pub fn running_time(&self) -> Option<gst::ClockTime> {
        if !self.is_playing() {
            return None;
        }
        let clock = self.pipeline.clock()?;
        let base = self.pipeline.base_time()?;
        clock.time()?.checked_sub(base)
    }

    pub fn wait_playing(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.is_playing() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.is_playing()
    }

    pub fn push_video(&self, buf: gst::Buffer) -> Result<(), gst::FlowError> {
        // The tap gets a ref-counted copy after the program push; it is non-blocking and infallible (M4 D2).
        let tap_copy = buf.clone();
        let r = self.video_count.push(buf);
        if r.is_ok() {
            self.monitor_tap.offer_video(&tap_copy);
        }
        r
    }

    /// Handle of the WHEP monitor (M4); always valid, answers `Disabled` when turned off.
    pub fn monitor(&self) -> MonitorHandle {
        self.monitor.clone()
    }

    /// Ask the encoder for an IDR (with SPS/PPS) at the video frame whose running time is `at`
    /// (the next frame when `None`). Used at item starts and fill -> content transitions so the
    /// first picture of an item is an IDR (splice point; also keeps it within the CPB).
    pub fn request_idr(&self, at: Option<gst::ClockTime>) {
        let ev = gst_video::UpstreamForceKeyUnitEvent::builder()
            .running_time(at)
            .all_headers(true)
            .build();
        if let Some(pad) = self.venc.static_pad("src") {
            if !pad.send_event(ev) {
                tracing::debug!("encoder ignored the force-key-unit request");
            }
        }
    }

    /// Injects one raw `splice_info_section` (built by `playout_core::scte35`, `pts_adjustment` 0,
    /// `pts_time` = program running time) as an mpegts-section event on the muxer's video pad.
    ///
    /// The muxer keeps one pending section per aggregate cycle (one video frame): the caller must
    /// not send more than one per frame (the engine queues them). Returns false when SCTE-35 is not
    /// configured or the event was not accepted.
    pub fn inject_scte35(&self, section: &[u8]) -> bool {
        let (Some(pid), Some(pad)) = (self.scte_pid, self.vmux_pad.as_ref()) else {
            return false;
        };
        // SAFETY: gst_mpegts_section_new takes ownership of a g_malloc'ed copy of the bytes; the
        // event takes ownership of the section.
        unsafe {
            let p = gst::glib::ffi::g_malloc(section.len()) as *mut u8;
            std::ptr::copy_nonoverlapping(section.as_ptr(), p, section.len());
            let sec = mpegts::gst_mpegts_section_new(pid, p, section.len());
            if sec.is_null() {
                return false;
            }
            let ev: gst::Event =
                gst::glib::translate::from_glib_full(mpegts::gst_event_new_mpegts_section(sec));
            pad.send_event(ev)
        }
    }

    /// Pushes program audio. The monitor gets its copy after the normalizer (pad probe on
    /// the `volume` src pad, ADR 0002 §6), not here.
    pub fn push_audio(&self, buf: gst::Buffer) -> Result<(), gst::FlowError> {
        self.audio_count.push(buf)
    }

    /// Live loudness control (ADR 0002); always valid, off by default.
    pub fn loudness(&self) -> LoudnessHandle {
        self.loudness.clone()
    }

    /// Queued bytes in the video appsrc (diagnostics / overload detection).
    pub fn video_backlog_bytes(&self) -> u64 {
        self.video.current_level_bytes()
    }

    /// Queued duration in the video appsrc, i.e. how far the encoder is behind what the engine
    /// has pushed. Bounded by [`INPUT_MAX_TIME`].
    pub fn video_backlog_time(&self) -> gst::ClockTime {
        gst::ClockTime::from_nseconds(u64_property(&self.video, "current-level-time").unwrap_or(0))
    }

    /// Buffers the input appsrcs dropped because their queue was full (encoder behind real time).
    /// Never panics: on GStreamer < 1.28 (no appsrc `dropped`) this is our own lower-bound
    /// estimate, see [`InputCounter`].
    pub fn input_drops(&self) -> InputDrops {
        InputDrops {
            video_frames: self.video_count.dropped(),
            audio_chunks: self.audio_count.dropped(),
        }
    }

    /// Sends EOS on both inputs and waits until it reaches the sink (or timeout).
    pub fn drain(&self, timeout: Duration) -> bool {
        if self.is_playing() {
            let _ = self.video.end_of_stream();
            let _ = self.audio.end_of_stream();
        }
        let mut eos = self.shared.eos.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !*eos {
            let now = Instant::now();
            if now >= deadline || !self.is_playing() {
                break;
            }
            eos = self
                .shared
                .eos_cv
                .wait_timeout(eos, deadline - now)
                .unwrap()
                .0;
        }
        let reached = *eos;
        drop(eos);
        if reached && !self.drain_grace.is_zero() {
            std::thread::sleep(self.drain_grace);
        }
        reached
    }

    /// Stops the supervisor and sets the pipeline to NULL.
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.supervisor.lock().unwrap().take() {
            let _ = h.join();
        } else {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }
}

impl Drop for ProgramPipeline {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn describe_error(msg: &gst::message::Error) -> String {
    let src = msg
        .src()
        .map(|s| s.path_string().to_string())
        .unwrap_or_else(|| "?".into());
    format!(
        "{src}: {} ({})",
        msg.error(),
        msg.debug().unwrap_or_default()
    )
}

fn supervise(
    pipeline: gst::Pipeline,
    shared: Arc<Shared>,
    status: StatusHandle,
    loudness: LoudnessHandle,
    delay: Duration,
) {
    let bus = pipeline.bus().expect("pipeline has a bus");
    let mut first = true;
    'outer: while !shared.shutdown.load(Ordering::Acquire) {
        status.update(|s| {
            s.output = if first {
                OutputState::Connecting
            } else {
                OutputState::Reconnecting
            }
        });
        bus.set_flushing(true);
        bus.set_flushing(false);
        *shared.eos.lock().unwrap() = false;

        // Bring up. A failing srtsink (peer unreachable) fails the state change.
        let up = match pipeline.set_state(gst::State::Playing) {
            Ok(_) => {
                // Live pipeline: wait for the state change to complete.
                let (res, cur, _) = pipeline.state(gst::ClockTime::from_seconds(10));
                res.is_ok() && cur == gst::State::Playing
            }
            Err(_) => false,
        };
        if !up {
            // Collect why, then retry.
            while let Some(m) = bus.pop() {
                if let gst::MessageView::Error(e) = m.view() {
                    tracing::warn!(error = %describe_error(e), "program output failed to start");
                    status.update(|s| s.last_error = Some(describe_error(e)));
                }
            }
            tracing::warn!(retry_in = ?delay, "program output not up (SRT peer unreachable?); retrying");
            let _ = pipeline.set_state(gst::State::Null);
            if sleep_unless(&shared, delay) {
                break;
            }
            first = false;
            continue;
        }

        shared.epoch.fetch_add(1, Ordering::AcqRel);
        shared.playing.store(true, Ordering::Release);
        status.update(|s| {
            s.output = OutputState::Up;
            if !first {
                s.output_restarts += 1;
            }
        });
        tracing::info!("program pipeline PLAYING");
        first = false;

        loop {
            if shared.shutdown.load(Ordering::Acquire) {
                break 'outer;
            }
            let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else {
                continue;
            };
            use gst::MessageView as V;
            match msg.view() {
                V::Error(e)
                    if e.src()
                        .is_some_and(|s| s.name().as_str() == crate::loudness::METER_NAME) =>
                {
                    // ADR 0002 §5: a meter fault never restarts the program pipeline.
                    loudness.fault_now(&format!("meter error: {}", describe_error(e)));
                }
                V::Element(el) => {
                    if let Some(st) = el.structure() {
                        loudness.on_element_message(st);
                    }
                }
                V::Error(e) => {
                    let d = describe_error(e);
                    tracing::error!(error = %d, "program pipeline error; restarting output");
                    status.update(|s| s.last_error = Some(d));
                    break;
                }
                V::Warning(w) => tracing::warn!(
                    "program pipeline warning: {} ({})",
                    w.error(),
                    w.debug().unwrap_or_default()
                ),
                V::Latency(_) => {
                    let _ = pipeline.recalculate_latency();
                }
                V::Eos(_) => {
                    tracing::info!("program pipeline EOS");
                    *shared.eos.lock().unwrap() = true;
                    shared.eos_cv.notify_all();
                }
                _ => {}
            }
        }
        // Error path: tear down and reconnect.
        shared.playing.store(false, Ordering::Release);
        status.update(|s| s.output = OutputState::Reconnecting);
        let _ = pipeline.set_state(gst::State::Null);
        if sleep_unless(&shared, delay) {
            break;
        }
    }
    shared.playing.store(false, Ordering::Release);
    let _ = pipeline.set_state(gst::State::Null);
    status.update(|s| s.output = OutputState::Down);
    shared.eos_cv.notify_all();
}

/// Sleeps `d` unless shutdown is requested. Returns true when shutting down.
fn sleep_unless(shared: &Shared, d: Duration) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if shared.shutdown.load(Ordering::Acquire) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    shared.shutdown.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    #[test]
    fn x264_preset_by_pixel_rate() {
        let p = |s: &str| super::default_x264_preset(&s.parse().unwrap());
        assert_eq!(p("1280x720@25"), "veryfast");
        assert_eq!(p("1280x720@50"), "veryfast");
        assert_eq!(p("1920x1080@25"), "veryfast");
        assert_eq!(p("1920x1080@30"), "veryfast");
        assert_eq!(p("1920x1080@29.97"), "veryfast");
        assert_eq!(p("1920x1080@50"), "superfast");
        assert_eq!(p("1920x1080@59.94"), "superfast");
        assert_eq!(p("3840x2160@25"), "superfast");
    }

    use super::*;
    use crate::format::AUDIO_CHUNK_SAMPLES;

    /// Issue #36: a missing or differently typed property is `None`, never a panic.
    #[test]
    fn u64_property_is_none_when_absent_or_mistyped() {
        gst::init().unwrap();
        let identity = gst::ElementFactory::make("identity").build().unwrap();
        assert_eq!(u64_property(&identity, "dropped"), None);
        assert_eq!(u64_property(&identity, "no-such-property"), None);
        // `name` exists but is a string.
        assert_eq!(u64_property(&identity, "name"), None);
        let q = gst::ElementFactory::make("queue").build().unwrap();
        assert_eq!(u64_property(&q, "max-size-time"), Some(1_000_000_000));
    }

    /// Issue #36: drops are counted without appsrc's `dropped` (GStreamer < 1.28). The native
    /// counter is disabled here so the fallback runs on every GStreamer version; where the
    /// native one exists, the fallback must not exceed it.
    #[test]
    fn appsrc_drops_are_counted_without_native_property() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("appsrc")
            .build()
            .unwrap()
            .downcast::<gst_app::AppSrc>()
            .unwrap();
        src.set_caps(Some(&gst::Caps::new_empty_simple("application/x-test")));
        src.set_format(gst::Format::Time);
        src.set_is_live(true);
        src.set_block(false);
        src.set_property("max-buffers", 5u64);
        src.set_property("max-bytes", 0u64);
        src.set_property("max-time", 0u64);
        src.set_property_from_str("leaky-type", "downstream");
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", false)
            .build()
            .unwrap();
        pipeline.add_many([src.upcast_ref(), &sink]).unwrap();
        src.link(&sink).unwrap();

        let fallback = InputCounter::new(&src, false);
        assert!(!fallback.native);
        assert_eq!(fallback.dropped(), 0);

        // Slow consumer: 20 ms per buffer.
        src.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                std::thread::sleep(Duration::from_millis(20));
                gst::PadProbeReturn::Ok
            })
            .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        const N: u64 = 60;
        for i in 0..N {
            let mut b = gst::Buffer::with_size(16).unwrap();
            b.get_mut()
                .unwrap()
                .set_pts(gst::ClockTime::from_mseconds(i * 10));
            fallback.push(b).expect("push accepted");
        }
        let est = fallback.dropped();
        let out = fallback.out();
        eprintln!("pushed {N}, out {out}, estimated dropped {est}");
        // Queue holds 5, a few left during the burst: the rest were dropped.
        assert!(est >= 30, "drops not counted: {est}");
        // Whatever is still queued leaves later, so dropped + out stays below pushed.
        assert!(est + out < N, "over-counted: {est}");
        if let Some(native) = u64_property(&src, "dropped") {
            assert!(est <= native, "estimate {est} > native {native}");
        }
        // Monotonic while the queue drains.
        std::thread::sleep(Duration::from_millis(200));
        assert!(fallback.dropped() >= est);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    /// ADR 0002: the meter and gain sit between `asrc` and `aconv`, off by default.
    #[test]
    fn loudness_chain_is_wired_and_off_by_default() {
        let fmt: ProgramFormat = "1920x1080@50".parse().unwrap();
        let cfg = ProgramConfig::new(fmt, Output::Null);
        let p = ProgramPipeline::new(&cfg, StatusHandle::default()).expect("program pipeline");
        let peer = |name: &str| {
            p.pipeline
                .by_name(name)
                .and_then(|e| e.static_pad("src"))
                .and_then(|pad| pad.peer())
                .and_then(|pad| pad.parent_element())
                .map(|e| e.name().to_string())
        };
        assert_eq!(peer("asrc").as_deref(), Some(crate::loudness::METER_NAME));
        assert_eq!(
            peer(crate::loudness::METER_NAME).as_deref(),
            Some(crate::loudness::VOLUME_NAME)
        );
        assert_eq!(peer(crate::loudness::VOLUME_NAME).as_deref(), Some("aconv"));
        let st = p.loudness().state();
        assert!(!st.enabled);
        let avol = p.pipeline.by_name(crate::loudness::VOLUME_NAME).unwrap();
        assert_eq!(avol.property::<f64>("volume"), 1.0);
        p.shutdown();
    }

    /// Issue #18: with an encoder slower than real time, the program input stays bounded by
    /// time (not by bytes, which grow with the frame size), drops are counted, and the
    /// pipeline keeps running.
    #[test]
    fn input_backlog_is_bounded_by_time_and_drops_are_counted() {
        let fmt: ProgramFormat = "1920x1080@50".parse().unwrap();
        let cfg = ProgramConfig::new(fmt, Output::Null);
        let status = StatusHandle::default();
        let p = ProgramPipeline::new(&cfg, status.clone()).expect("program pipeline");

        // Deliberately slow consumer: every video buffer leaving the appsrc takes 60 ms
        // (about 16 fps against 50 fps pushed).
        let vpad = p.video.static_pad("src").unwrap();
        let probe = vpad
            .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                std::thread::sleep(Duration::from_millis(60));
                gst::PadProbeReturn::Ok
            })
            .unwrap();

        p.start();
        assert!(
            p.wait_playing(Duration::from_secs(10)),
            "program not PLAYING"
        );

        let frame = fmt.frame_duration();
        let base = p.running_time().unwrap_or_default() + gst::ClockTime::from_mseconds(100);
        let t0 = Instant::now();
        let (mut v_n, mut a_n) = (0u64, 0u64);
        // Pushes frames paced on the wall clock (the engine paces on the pipeline clock); returns
        // the largest video input backlog seen (time, bytes).
        let mut push_for = |p: &ProgramPipeline, secs: u64| {
            let mut max_backlog = gst::ClockTime::ZERO;
            let mut max_bytes = 0u64;
            let end = v_n + secs * 50;
            while v_n < end {
                let due = t0 + Duration::from_nanos(fmt.video_pts(v_n).nseconds());
                if let Some(d) = due.checked_duration_since(Instant::now()) {
                    std::thread::sleep(d);
                }
                let mut b = fmt.black_frame();
                {
                    let b = b.make_mut();
                    b.set_pts(base + fmt.video_pts(v_n));
                    b.set_duration(frame);
                }
                p.push_video(b).expect("video push accepted");
                v_n += 1;
                while fmt.audio_pts(a_n * AUDIO_CHUNK_SAMPLES) < fmt.video_pts(v_n) {
                    let mut b = fmt.silence_chunk();
                    {
                        let b = b.make_mut();
                        b.set_pts(base + fmt.audio_pts(a_n * AUDIO_CHUNK_SAMPLES));
                        b.set_duration(
                            fmt.audio_pts((a_n + 1) * AUDIO_CHUNK_SAMPLES)
                                - fmt.audio_pts(a_n * AUDIO_CHUNK_SAMPLES),
                        );
                    }
                    p.push_audio(b).expect("audio push accepted");
                    a_n += 1;
                }
                max_backlog = max_backlog.max(p.video_backlog_time());
                max_bytes = max_bytes.max(p.video_backlog_bytes());
            }
            (max_backlog, max_bytes)
        };

        let (max_backlog, max_bytes) = push_for(&p, 4);
        let drops = p.input_drops();
        eprintln!("slow phase: max backlog {max_backlog}, max bytes {max_bytes}, drops {drops:?}");
        // Bound plus one frame (appsrc drops before enqueueing); generous margin on top.
        assert!(
            max_backlog <= INPUT_MAX_TIME + gst::ClockTime::from_mseconds(200),
            "backlog {max_backlog} exceeds the time bound"
        );
        // 1 s of 1080p I420 is ~150 MiB: the time bound, not the 256 MiB byte cap, applied.
        assert!(max_bytes < 200 * 1024 * 1024, "backlog {max_bytes} bytes");
        // 200 frames pushed, at most ~70 consumed and ~50 queued: well over 20 dropped.
        assert!(drops.video_frames >= 20, "drops not counted: {drops:?}");
        assert!(p.is_playing(), "program pipeline stopped under overload");

        // Consumer recovers: frames flow again and the pipeline is still up.
        vpad.remove_probe(probe);
        let out_before = p.video_count.out();
        let (max_backlog, _) = push_for(&p, 1);
        let out_after = p.video_count.out();
        eprintln!("recovered: backlog {max_backlog}, out {out_before} -> {out_after}");
        assert!(
            out_after > out_before + 25,
            "frames not flowing after recovery"
        );
        assert!(p.is_playing());
        let s = status.snapshot();
        assert_eq!(s.output, OutputState::Up);
        assert_eq!(s.output_restarts, 0);
        assert!(s.last_error.is_none(), "{:?}", s.last_error);
        p.shutdown();
    }
}
