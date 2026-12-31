//! Clip pipelines: probe, validate against the program format, decode to raw frames.
//!
//! A clip is decoded in its own pipeline (`uridecodebin3` -> convert -> appsink) and the
//! decoded buffers are handed to the engine through bounded queues, which also provides
//! back-pressure: a preloaded clip decodes ahead only as far as the queues allow.
//! There is deliberately NO scaling, frame-rate conversion, resampling or channel
//! conversion (ADR 0001 §11); a clip that does not match the program format is rejected
//! with [`ClipError::FormatMismatch`].

use crate::format::ProgramFormat;
use crate::queue::BoundedQueue;
use anyhow::Context;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_pbutils as pbutils;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ClipError {
    #[error("cannot probe {uri}: {msg}")]
    Probe { uri: String, msg: String },
    #[error("{uri} has neither video nor audio")]
    NoMedia { uri: String },
    #[error("format mismatch for {uri}: {msg} (no scaling/rate conversion is performed)")]
    FormatMismatch { uri: String, msg: String },
    #[error("cannot decode {uri}: {msg}")]
    Decode { uri: String, msg: String },
    /// A playlist item could not be resolved to media. The engine skips the item and puts
    /// `fallback` worth of black/silence on air instead of stopping.
    #[error("cannot resolve item {item_id}: {msg}")]
    Resolve {
        item_id: String,
        msg: String,
        fallback: Duration,
    },
}

/// What to play: a URI plus an optional frame-exact trim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipSpec {
    pub uri: String,
    /// In-point within the media (accurate seek, frame exact).
    pub trim_start: Option<gst::ClockTime>,
    /// Length to play from the in-point.
    pub duration: Option<gst::ClockTime>,
}

impl ClipSpec {
    pub fn from_uri(uri: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            trim_start: None,
            duration: None,
        }
    }

    pub fn from_path(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let p = std::fs::canonicalize(path.as_ref())
            .with_context(|| format!("cannot open {}", path.as_ref().display()))?;
        let uri = gst::glib::filename_to_uri(&p, None).context("path to uri")?;
        Ok(Self::from_uri(uri.as_str()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub fps_num: i32,
    pub fps_den: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channels: u32,
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
    pub duration: Option<gst::ClockTime>,
}

/// Probes a URI with the GStreamer discoverer.
pub fn probe(uri: &str, timeout: Duration) -> Result<MediaInfo, ClipError> {
    let err = |msg: String| ClipError::Probe {
        uri: uri.to_string(),
        msg,
    };
    gst::init().map_err(|e| err(e.to_string()))?;
    let disco = pbutils::Discoverer::new(gst::ClockTime::from_nseconds(timeout.as_nanos() as u64))
        .map_err(|e| err(e.to_string()))?;
    let info = disco.discover_uri(uri).map_err(|e| err(e.to_string()))?;
    match info.result() {
        pbutils::DiscovererResult::Ok => {}
        other => return Err(err(format!("discoverer result {other:?}"))),
    }
    let video = info.video_streams().first().map(|v| {
        let fr = v.framerate();
        VideoInfo {
            width: v.width(),
            height: v.height(),
            fps_num: fr.numer(),
            fps_den: fr.denom(),
        }
    });
    let audio = info.audio_streams().first().map(|a| AudioInfo {
        sample_rate: a.sample_rate(),
        channels: a.channels(),
    });
    Ok(MediaInfo {
        video,
        audio,
        duration: info.duration(),
    })
}

/// Checks probed media against the program format. Pure; unit-testable.
pub fn validate(uri: &str, info: &MediaInfo, fmt: &ProgramFormat) -> Result<(), ClipError> {
    let mismatch = |msg: String| ClipError::FormatMismatch {
        uri: uri.to_string(),
        msg,
    };
    if info.video.is_none() && info.audio.is_none() {
        return Err(ClipError::NoMedia {
            uri: uri.to_string(),
        });
    }
    if let Some(v) = info.video {
        if v.width != fmt.width || v.height != fmt.height {
            return Err(mismatch(format!(
                "video is {}x{}, program is {}x{}",
                v.width, v.height, fmt.width, fmt.height
            )));
        }
        // Compare fractions by cross-multiplication.
        if v.fps_den <= 0
            || v.fps_num as i64 * fmt.fps_den as i64 != fmt.fps_num as i64 * v.fps_den as i64
        {
            return Err(mismatch(format!(
                "video frame rate is {}/{}, program is {}/{}",
                v.fps_num, v.fps_den, fmt.fps_num, fmt.fps_den
            )));
        }
    }
    if let Some(a) = info.audio {
        if a.sample_rate != fmt.sample_rate || a.channels != fmt.channels {
            return Err(mismatch(format!(
                "audio is {} Hz {}ch, program is {} Hz {}ch",
                a.sample_rate, a.channels, fmt.sample_rate, fmt.channels
            )));
        }
    }
    Ok(())
}

/// Checks the format a flow declares (TAMS `essence_parameters`) against the program
/// format before the clip goes to air (ADR 0001 §11). Unknown (None) fields are skipped
/// here; the decoded caps are checked again once data flows. Same messages as
/// [`validate`], so operators see one kind of mismatch error.
pub fn validate_flow_format(
    label: &str,
    f: &playout_core::FlowFormat,
    fmt: &ProgramFormat,
) -> Result<(), ClipError> {
    let mismatch = |msg: String| ClipError::FormatMismatch {
        uri: label.to_string(),
        msg,
    };
    if let (Some(w), Some(h)) = (f.width, f.height) {
        if w != fmt.width || h != fmt.height {
            return Err(mismatch(format!(
                "video is {w}x{h}, program is {}x{}",
                fmt.width, fmt.height
            )));
        }
    }
    if let Some((n, d)) = f.frame_rate {
        if d == 0 || n as u64 * fmt.fps_den as u64 != fmt.fps_num as u64 * d as u64 {
            return Err(mismatch(format!(
                "video frame rate is {n}/{d}, program is {}/{}",
                fmt.fps_num, fmt.fps_den
            )));
        }
    }
    if let Some(rate) = f.audio_sample_rate {
        if rate != fmt.sample_rate {
            return Err(mismatch(format!(
                "audio is {rate} Hz, program is {} Hz",
                fmt.sample_rate
            )));
        }
    }
    if let Some(ch) = f.audio_channels {
        if ch != fmt.channels {
            return Err(mismatch(format!(
                "audio is {ch}ch, program is {}ch",
                fmt.channels
            )));
        }
    }
    Ok(())
}

/// Decoded-buffer queue capacities.
///
/// The video bound is time, not frames: a frame count grows in memory with the format
/// (issue #10: 40 frames are 119 MiB at 1080p I420 and two decoders are alive during preload).
/// [`QueueSizes::video_frames`] converts it for a format. Audio stays counted in buffers: they are
/// small (about 8 KiB for 1024 stereo F32 samples) and their size does not depend on the video format.
#[derive(Debug, Clone, Copy)]
pub struct QueueSizes {
    /// Decoded video held per clip decoder, as play time.
    pub video: Duration,
    pub audio_buffers: usize,
}

/// Lower bound of a video queue in frames, whatever the frame rate (the engine waits for up to
/// 20 frames before it takes a clip on air; see `Engine::check_ready`).
pub const MIN_VIDEO_QUEUE_FRAMES: usize = 20;

impl Default for QueueSizes {
    fn default() -> Self {
        Self {
            // 25 frames at 25 fps, 50 at 50 fps (1080p I420: about 148 MiB per decoder).
            video: Duration::from_secs(1),
            audio_buffers: 400,
        }
    }
}

impl QueueSizes {
    /// The video bound in frames for `fmt`: `video * fps`, rounded up, at least
    /// [`MIN_VIDEO_QUEUE_FRAMES`].
    pub fn video_frames(&self, fmt: &ProgramFormat) -> usize {
        let ns = self.video.as_nanos();
        let frames = (ns * u128::from(fmt.fps_num))
            .div_ceil(1_000_000_000u128 * u128::from(fmt.fps_den.max(1)));
        usize::try_from(frames)
            .unwrap_or(usize::MAX)
            .max(MIN_VIDEO_QUEUE_FRAMES)
    }
}

/// A running (prerolled) clip decoder.
pub struct ClipDecoder {
    pub spec: ClipSpec,
    pub info: MediaInfo,
    /// Present when the clip has video.
    pub video: Option<Arc<BoundedQueue<gst::Buffer>>>,
    /// Present when the clip has audio.
    pub audio: Option<Arc<BoundedQueue<gst::Buffer>>>,
    /// None for segment clips, which run their own decode threads (see `segment.rs`).
    pipeline: Option<gst::Pipeline>,
    error: Arc<Mutex<Option<String>>>,
    stopped: AtomicBool,
    on_stop: Option<Box<dyn Fn() + Send + Sync>>,
    /// Live clips: the feed that anchors and refills the clip (M3b).
    pub live: Option<crate::segment::LiveFeed>,
}

fn mk(factory: &str) -> Result<gst::Element, ClipError> {
    gst::ElementFactory::make(factory)
        .build()
        .map_err(|e| ClipError::Decode {
            uri: String::new(),
            msg: format!("element {factory}: {e}"),
        })
}

impl ClipDecoder {
    /// Probes, validates, builds and prerolls the clip pipeline, then starts it playing.
    /// Blocking; call from a worker thread when preloading.
    pub fn open(spec: ClipSpec, fmt: &ProgramFormat, sizes: QueueSizes) -> Result<Self, ClipError> {
        let info = probe(&spec.uri, Duration::from_secs(10))?;
        validate(&spec.uri, &info, fmt)?;
        Self::open_validated(spec, info, fmt, sizes)
    }

    fn open_validated(
        spec: ClipSpec,
        info: MediaInfo,
        fmt: &ProgramFormat,
        sizes: QueueSizes,
    ) -> Result<Self, ClipError> {
        let uri = spec.uri.clone();
        let derr = |msg: String| ClipError::Decode {
            uri: uri.clone(),
            msg,
        };
        let pipeline = gst::Pipeline::new();
        let dec = mk("uridecodebin3")?;
        dec.set_property("uri", &spec.uri);
        pipeline.add(&dec).map_err(|e| derr(e.to_string()))?;

        let error = Arc::new(Mutex::new(None::<String>));
        let mut video_q = None;
        let mut audio_q = None;
        let mut video_entry: Option<gst::Element> = None;
        let mut audio_entry: Option<gst::Element> = None;

        if info.video.is_some() {
            let q = Arc::new(BoundedQueue::new(sizes.video_frames(fmt)));
            let conv = mk("videoconvert")?;
            let caps = mk("capsfilter")?;
            caps.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("format", "I420")
                    .build(),
            );
            let sink = make_sink(q.clone(), error.clone(), SinkCheck::Video(*fmt), &uri);
            pipeline
                .add_many([&conv, &caps, sink.upcast_ref()])
                .map_err(|e| derr(e.to_string()))?;
            gst::Element::link_many([&conv, &caps, sink.upcast_ref()])
                .map_err(|e| derr(e.to_string()))?;
            video_entry = Some(conv);
            video_q = Some(q);
        }
        if info.audio.is_some() {
            let q = Arc::new(BoundedQueue::new(sizes.audio_buffers));
            let conv = mk("audioconvert")?;
            let caps = mk("capsfilter")?;
            caps.set_property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .field("layout", "interleaved")
                    .build(),
            );
            let sink = make_sink(q.clone(), error.clone(), SinkCheck::Audio(*fmt), &uri);
            pipeline
                .add_many([&conv, &caps, sink.upcast_ref()])
                .map_err(|e| derr(e.to_string()))?;
            gst::Element::link_many([&conv, &caps, sink.upcast_ref()])
                .map_err(|e| derr(e.to_string()))?;
            audio_entry = Some(conv);
            audio_q = Some(q);
        }

        dec.connect_pad_added(move |_, pad| {
            let name = pad
                .current_caps()
                .or_else(|| Some(pad.query_caps(None)))
                .and_then(|c| c.structure(0).map(|s| s.name().to_string()))
                .unwrap_or_default();
            let entry = if name.starts_with("video/") {
                video_entry.as_ref()
            } else if name.starts_with("audio/") {
                audio_entry.as_ref()
            } else {
                None
            };
            if let Some(e) = entry {
                if let Some(sinkpad) = e.static_pad("sink") {
                    if !sinkpad.is_linked() {
                        if let Err(err) = pad.link(&sinkpad) {
                            tracing::warn!(?err, "failed to link decoder pad");
                        }
                    }
                }
            }
        });

        let this = Self {
            spec: spec.clone(),
            info,
            video: video_q,
            audio: audio_q,
            pipeline: Some(pipeline),
            error,
            stopped: AtomicBool::new(false),
            on_stop: None,
            live: None,
        };
        let pipeline = this.pipeline.as_ref().unwrap();

        // Preroll.
        if pipeline.set_state(gst::State::Paused).is_err() {
            return Err(derr(
                this.bus_error().unwrap_or_else(|| "cannot pause".into()),
            ));
        }
        let (res, _, _) = pipeline.state(gst::ClockTime::from_seconds(15));
        if res.is_err() {
            return Err(derr(
                this.bus_error()
                    .unwrap_or_else(|| "preroll failed or timed out".into()),
            ));
        }
        if spec.trim_start.is_some() || spec.duration.is_some() {
            let start = spec.trim_start.unwrap_or(gst::ClockTime::ZERO);
            let stop = spec.duration.map(|d| start + d);
            pipeline
                .seek(
                    1.0,
                    gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                    gst::SeekType::Set,
                    start,
                    if stop.is_some() {
                        gst::SeekType::Set
                    } else {
                        gst::SeekType::None
                    },
                    stop,
                )
                .map_err(|e| derr(format!("trim seek failed: {e}")))?;
            let (res, _, _) = pipeline.state(gst::ClockTime::from_seconds(15));
            if res.is_err() {
                return Err(derr(
                    this.bus_error().unwrap_or_else(|| "seek failed".into()),
                ));
            }
        }
        if pipeline.set_state(gst::State::Playing).is_err() {
            return Err(derr(
                this.bus_error().unwrap_or_else(|| "cannot play".into()),
            ));
        }
        Ok(this)
    }

    /// Wraps queues fed by external decode threads (segment clips).
    pub(crate) fn external(
        spec: ClipSpec,
        info: MediaInfo,
        video: Option<Arc<BoundedQueue<gst::Buffer>>>,
        audio: Option<Arc<BoundedQueue<gst::Buffer>>>,
        error: Arc<Mutex<Option<String>>>,
        on_stop: Box<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            spec,
            info,
            video,
            audio,
            pipeline: None,
            error,
            stopped: AtomicBool::new(false),
            on_stop: Some(on_stop),
            live: None,
        }
    }

    fn bus_error(&self) -> Option<String> {
        let bus = self.pipeline.as_ref()?.bus()?;
        while let Some(m) = bus.pop() {
            if let gst::MessageView::Error(e) = m.view() {
                return Some(format!("{} ({})", e.error(), e.debug().unwrap_or_default()));
            }
        }
        None
    }

    /// Returns the first error seen (format mismatch in decoded caps, pipeline error).
    /// Errors are logged here, never panicked on.
    pub fn poll_error(&self) -> Option<String> {
        if let Some(e) = self.error.lock().unwrap().clone() {
            return Some(e);
        }
        if let Some(e) = self.bus_error() {
            tracing::error!(uri = %self.spec.uri, error = %e, "clip pipeline error");
            *self.error.lock().unwrap() = Some(e.clone());
            if let Some(q) = &self.video {
                q.close();
            }
            if let Some(q) = &self.audio {
                q.close();
            }
            return Some(e);
        }
        None
    }

    /// Decoder side has produced all data (queues may still hold buffered frames).
    pub fn decode_finished(&self) -> bool {
        self.video.as_ref().is_none_or(|q| q.is_closed())
            && self.audio.as_ref().is_none_or(|q| q.is_closed())
    }

    /// Expected play length of the clip, when known.
    pub fn duration(&self) -> Option<gst::ClockTime> {
        if let Some(d) = self.spec.duration {
            return Some(d);
        }
        let total = self.info.duration?;
        total.checked_sub(self.spec.trim_start.unwrap_or(gst::ClockTime::ZERO))
    }

    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(q) = &self.video {
            q.abort();
        }
        if let Some(q) = &self.audio {
            q.abort();
        }
        if let Some(p) = &self.pipeline {
            let _ = p.set_state(gst::State::Null);
        }
        if let Some(f) = &self.on_stop {
            f();
        }
    }
}

impl Drop for ClipDecoder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SinkCheck {
    Video(ProgramFormat),
    Audio(ProgramFormat),
}

fn make_sink(
    q: Arc<BoundedQueue<gst::Buffer>>,
    error: Arc<Mutex<Option<String>>>,
    check: SinkCheck,
    uri: &str,
) -> gst_app::AppSink {
    let sink = gst_app::AppSink::builder().sync(false).build();
    let q_eos = q.clone();
    let uri = uri.to_string();
    let mut checked = false;
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if !checked {
                    checked = true;
                    if let Some(msg) = sample.caps().and_then(|c| check_caps(c, check)) {
                        let msg = format!("format mismatch for {uri}: {msg} (no scaling/rate conversion is performed)");
                        tracing::error!("{msg}");
                        *error.lock().unwrap() = Some(msg);
                        q.close();
                        return Err(gst::FlowError::Error);
                    }
                }
                let Some(buf) = sample.buffer_owned() else {
                    return Ok(gst::FlowSuccess::Ok);
                };
                if q.push(buf) {
                    Ok(gst::FlowSuccess::Ok)
                } else {
                    Err(gst::FlowError::Flushing)
                }
            })
            .eos(move |_| q_eos.close())
            .build(),
    );
    sink
}

/// Verifies the actually decoded caps (defence in depth next to the probe).
pub(crate) fn check_caps(caps: &gst::CapsRef, check: SinkCheck) -> Option<String> {
    let s = caps.structure(0)?;
    match check {
        SinkCheck::Video(f) => {
            let w = s.get::<i32>("width").ok()?;
            let h = s.get::<i32>("height").ok()?;
            if w as u32 != f.width || h as u32 != f.height {
                return Some(format!(
                    "decoded video is {w}x{h}, program is {}x{}",
                    f.width, f.height
                ));
            }
            if let Ok(fr) = s.get::<gst::Fraction>("framerate") {
                // 0/1 means variable/unknown rate; cannot be checked here.
                if fr.numer() != 0
                    && fr.numer() as i64 * f.fps_den as i64 != f.fps_num as i64 * fr.denom() as i64
                {
                    return Some(format!(
                        "decoded frame rate is {}/{}, program is {}/{}",
                        fr.numer(),
                        fr.denom(),
                        f.fps_num,
                        f.fps_den
                    ));
                }
            }
            None
        }
        SinkCheck::Audio(f) => {
            let rate = s.get::<i32>("rate").ok()?;
            let ch = s.get::<i32>("channels").ok()?;
            if rate as u32 != f.sample_rate || ch as u32 != f.channels {
                return Some(format!(
                    "decoded audio is {rate} Hz {ch}ch, program is {} Hz {}ch",
                    f.sample_rate, f.channels
                ));
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn video_queue_bound_is_time() {
        let q = super::QueueSizes::default();
        let f = |s: &str| s.parse::<crate::format::ProgramFormat>().unwrap();
        assert_eq!(q.video_frames(&f("1280x720@25")), 25);
        assert_eq!(q.video_frames(&f("1920x1080@50")), 50);
        assert_eq!(q.video_frames(&f("1920x1080@29.97")), 30);
        // Never below the engine's on-air threshold.
        assert_eq!(
            q.video_frames(&f("320x180@10")),
            super::MIN_VIDEO_QUEUE_FRAMES
        );
    }

    use super::*;

    fn info(w: u32, h: u32, n: i32, d: i32, rate: u32, ch: u32) -> MediaInfo {
        MediaInfo {
            video: Some(VideoInfo {
                width: w,
                height: h,
                fps_num: n,
                fps_den: d,
            }),
            audio: Some(AudioInfo {
                sample_rate: rate,
                channels: ch,
            }),
            duration: None,
        }
    }

    #[test]
    fn validate_accepts_match_and_rejects_mismatch() {
        let f = ProgramFormat::default();
        assert!(validate("x", &info(1280, 720, 25, 1, 48000, 2), &f).is_ok());
        // 50/2 is the same rate as 25/1.
        assert!(validate("x", &info(1280, 720, 50, 2, 48000, 2), &f).is_ok());
        for bad in [
            info(1920, 1080, 25, 1, 48000, 2),
            info(1280, 720, 30, 1, 48000, 2),
            info(1280, 720, 30000, 1001, 48000, 2),
            info(1280, 720, 25, 1, 44100, 2),
            info(1280, 720, 25, 1, 48000, 1),
        ] {
            let e = validate("x", &bad, &f).unwrap_err();
            assert!(matches!(e, ClipError::FormatMismatch { .. }), "{e}");
            assert!(e.to_string().contains("no scaling"));
        }
        let empty = MediaInfo {
            video: None,
            audio: None,
            duration: None,
        };
        assert!(matches!(
            validate("x", &empty, &f),
            Err(ClipError::NoMedia { .. })
        ));
    }
}
