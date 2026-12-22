//! Loudness normalization in the program audio path (ADR 0002, issue #16).
//!
//! `asrc ! ebur128level (aloud) ! volume (avol) ! [limiter probe] ! audioconvert`. The meter
//! always measures; the gain controller from `playout-core` sets `volume` from the 1 s
//! `ebur128-level` bus messages; the look-ahead true-peak limiter ([`crate::limiter`]) runs in
//! a buffer probe on the `volume` src pad. Switching only changes properties; no pad is ever
//! relinked. Off = `volume` 1.0 (GStreamer passes through) and limiter disabled, so the samples
//! into the encoder are the bit-exact input, delayed by the limiter's constant look-ahead
//! ([`LoudnessHandle::latency_frames`], ~1.3 ms; the buffer timestamps are not changed).
//!
//! A fault (non-finite samples, an error from the meter, a panic in the limiter) falls back to
//! pass-through, is logged and emits a [`EventKind::LoudnessFault`] status event; the program
//! pipeline keeps running. A new [`LoudnessHandle::apply`] clears the fault.

use crate::limiter::TruePeakLimiter;
use crate::status::{EventKind, StatusHandle};
use gstreamer as gst;
use gstreamer::prelude::*;
use playout_core::loudness::{
    measured_value, GainInput, GainParams, GainState, LoudnessError, LoudnessMeasured,
    LoudnessPreset, LoudnessSettings, LoudnessState,
};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard};

/// Name of the `ebur128level` element in the program pipeline.
pub const METER_NAME: &str = "aloud";
/// Name of the gain `volume` element in the program pipeline.
pub const VOLUME_NAME: &str = "avol";
/// Bus message structure posted by `ebur128level`.
const METER_MESSAGE: &str = "ebur128-level";
/// Fallback controller step when the meter's running time is missing.
const DEFAULT_INTERVAL_S: f64 = 1.0;

#[derive(Debug)]
struct Ctl {
    settings: LoudnessSettings,
    measured: LoudnessMeasured,
    params: GainParams,
    gain: GainState,
    /// Running time of the previous meter message, ns.
    last_rt: Option<u64>,
    boundary: bool,
    fault: Option<String>,
}

struct Shared {
    ctl: Mutex<Ctl>,
    limiter: Mutex<TruePeakLimiter>,
    volume: gst::Element,
    status: StatusHandle,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Live control of the program loudness normalization (cloneable, `Send + Sync`).
#[derive(Clone)]
pub struct LoudnessHandle(Arc<Shared>);

impl std::fmt::Debug for LoudnessHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoudnessHandle").finish_non_exhaustive()
    }
}

impl LoudnessHandle {
    /// Handle for the `volume` element of a program pipeline; starts off (default settings).
    pub(crate) fn new(
        volume: gst::Element,
        status: StatusHandle,
        channels: u32,
        rate: u32,
    ) -> Self {
        let settings = LoudnessSettings::default();
        let params = GainParams::default();
        let mut limiter = TruePeakLimiter::new(channels as usize, rate, -1.0);
        if let Ok(t) = settings.validate() {
            limiter.set_ceiling_dbtp(t.true_peak_dbtp);
        }
        volume.set_property("volume", 1.0f64);
        LoudnessHandle(Arc::new(Shared {
            ctl: Mutex::new(Ctl {
                settings,
                measured: LoudnessMeasured::default(),
                params,
                gain: GainState::new(&params),
                last_rt: None,
                boundary: false,
                fault: None,
            }),
            limiter: Mutex::new(limiter),
            volume,
            status,
        }))
    }

    /// Effective settings plus the latest measurement. `enabled` is false while faulted.
    pub fn state(&self) -> LoudnessState {
        let c = lock(&self.0.ctl);
        let mut s = c.settings;
        s.enabled = s.enabled && c.fault.is_none();
        let m = c.measured;
        LoudnessState::new(&s, m).unwrap_or(LoudnessState {
            enabled: false,
            preset: LoudnessPreset::default(),
            target_lufs: -23.0,
            true_peak_dbtp: -1.0,
            measured: m,
        })
    }

    /// Last fault reason, if normalization fell back to pass-through.
    pub fn fault(&self) -> Option<String> {
        lock(&self.0.ctl).fault.clone()
    }

    /// Constant look-ahead delay of the limiter in frames (also active when off).
    pub fn latency_frames(&self) -> usize {
        lock(&self.0.limiter).latency_frames()
    }

    /// Validate and apply settings live; clears a previous fault. Turning on starts from the
    /// start gain and moves through the slew limit; turning off sets `volume` to 1.0.
    pub fn apply(&self, settings: LoudnessSettings) -> Result<LoudnessState, LoudnessError> {
        let target = settings.validate()?;
        {
            let mut c = lock(&self.0.ctl);
            let was_on = c.settings.enabled && c.fault.is_none();
            c.settings = settings;
            c.fault = None;
            if !settings.enabled || !was_on {
                c.gain = GainState::new(&c.params);
                c.last_rt = None;
            }
            let mut l = lock(&self.0.limiter);
            l.set_ceiling_dbtp(target.true_peak_dbtp);
            l.set_enabled(settings.enabled);
        }
        let vol = if settings.enabled {
            lock(&self.0.ctl).gain.linear()
        } else {
            1.0
        };
        self.set_volume(vol);
        tracing::info!(
            enabled = settings.enabled,
            target_lufs = target.target_lufs,
            true_peak_dbtp = target.true_peak_dbtp,
            "loudness settings applied"
        );
        Ok(self.state())
    }

    /// An item boundary happened: the next controller update aims for the start gain.
    pub fn mark_item_boundary(&self) {
        lock(&self.0.ctl).boundary = true;
    }

    fn set_volume(&self, v: f64) {
        let v = if v.is_finite() {
            v.clamp(0.0, 10.0)
        } else {
            1.0
        };
        self.0.volume.set_property("volume", v);
    }

    /// Fall back to pass-through (ADR 0002 §5). Logged and reported once per fault.
    pub(crate) fn fault_now(&self, reason: &str) {
        {
            let mut c = lock(&self.0.ctl);
            if c.fault.is_some() {
                return;
            }
            c.fault = Some(reason.to_string());
            c.gain = GainState::new(&c.params);
        }
        lock(&self.0.limiter).bypass_now();
        self.set_volume(1.0);
        tracing::warn!(reason, "loudness fault; falling back to pass-through");
        self.0.status.push_event(
            EventKind::LoudnessFault,
            None,
            format!("loudness normalization off (pass-through): {reason}"),
        );
    }

    fn active(&self) -> bool {
        let c = lock(&self.0.ctl);
        c.settings.enabled && c.fault.is_none()
    }

    /// Handle one bus message; returns true when it was a meter message.
    pub(crate) fn on_element_message(&self, s: &gst::StructureRef) -> bool {
        if s.name() != METER_MESSAGE {
            return false;
        }
        let f = |name: &str| s.get::<f64>(name).ok().and_then(measured_value);
        let true_peak = s.get::<gst::Array>("true-peak").ok().and_then(|a| {
            a.iter()
                .filter_map(|v| v.get::<f64>().ok())
                .filter(|v| v.is_finite())
                .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
                .and_then(|lin| measured_value(20.0 * lin.max(1e-12).log10()))
        });
        let measured = LoudnessMeasured {
            momentary_lufs: f("momentary-loudness"),
            short_term_lufs: f("shortterm-loudness"),
            integrated_lufs: f("global-loudness"),
            loudness_range_lu: f("loudness-range"),
            true_peak_dbtp: true_peak,
        };
        let rt = s
            .get::<Option<gst::ClockTime>>("running-time")
            .ok()
            .flatten()
            .map(|t| t.nseconds());
        let vol = {
            let mut c = lock(&self.0.ctl);
            c.measured = measured;
            let elapsed_s = match (c.last_rt, rt) {
                (Some(a), Some(b)) if b > a => ((b - a) as f64 / 1e9).min(5.0),
                _ => DEFAULT_INTERVAL_S,
            };
            c.last_rt = rt;
            if !(c.settings.enabled && c.fault.is_none()) {
                return true;
            }
            let Ok(target) = c.settings.validate() else {
                return true;
            };
            let input = GainInput {
                target_lufs: target.target_lufs,
                short_term_lufs: measured.short_term_lufs,
                elapsed_s,
                item_boundary: std::mem::take(&mut c.boundary),
            };
            c.gain = c.gain.step(&c.params, input);
            c.gain.linear()
        };
        if vol.is_finite() {
            self.set_volume(vol);
        } else {
            self.fault_now("controller produced a non-finite gain");
        }
        true
    }

    /// Run the limiter on one program audio buffer (interleaved F32LE) in place.
    pub(crate) fn process_buffer(&self, buf: &mut gst::BufferRef) {
        let Ok(mut map) = buf.map_writable() else {
            return;
        };
        let bytes = map.as_mut_slice();
        let mut samples: Vec<f32> = bytes
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            .collect();
        let report = {
            let mut l = lock(&self.0.limiter);
            catch_unwind(AssertUnwindSafe(|| l.process(&mut samples)))
        };
        match report {
            Ok(r) => {
                for (b, x) in bytes.chunks_exact_mut(4).zip(samples.iter()) {
                    b.copy_from_slice(&x.to_le_bytes());
                }
                if r.non_finite && self.active() {
                    drop(map);
                    self.fault_now("non-finite audio samples");
                }
            }
            Err(_) => {
                // Leave the buffer as it came in; the delay line state is unknown, so reset.
                drop(map);
                self.fault_now("limiter panicked");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! The program's loudness chain (`appsrc ! ebur128level ! volume ! [limiter probe]`) in
    //! isolation, non-live so it runs faster than real time; the controller is fed from the
    //! bus exactly as the program supervisor does.
    use super::*;
    use crate::format::ProgramFormat;
    use gstreamer_app as gst_app;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const RATE: usize = 48_000;
    const CHUNK: usize = 1024;

    struct Run {
        out: Vec<f32>,
        /// (pts, duration) per output buffer, ns.
        times: Vec<(u64, u64)>,
        chunks_in: usize,
        volume_end: f64,
    }

    fn sine(amp: f32, secs: f64) -> Vec<f32> {
        let n = (RATE as f64 * secs) as usize;
        (0..n)
            .flat_map(|i| {
                let x = amp * (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / RATE as f32).sin();
                [x, x]
            })
            .collect()
    }

    fn pts(frame: usize) -> u64 {
        frame as u64 * 1_000_000_000 / RATE as u64
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
    }

    fn run(
        settings: Option<LoudnessSettings>,
        input: &[f32],
        nan_chunk: Option<usize>,
    ) -> (Run, LoudnessHandle, StatusHandle) {
        gst::init().unwrap();
        crate::register_plugins().unwrap();
        let f: ProgramFormat = "1920x1080@50".parse().unwrap();
        let pipeline = gst::Pipeline::new();
        let src = gst_app::AppSrc::builder()
            .caps(&f.audio_caps())
            .format(gst::Format::Time)
            .block(true)
            .build();
        let meter = gst::ElementFactory::make("ebur128level")
            .name(METER_NAME)
            .property("interval", gst::ClockTime::SECOND.nseconds())
            .build()
            .unwrap();
        let vol = gst::ElementFactory::make("volume")
            .name(VOLUME_NAME)
            .build()
            .unwrap();
        let sink = gst_app::AppSink::builder().sync(false).build();
        pipeline
            .add_many([src.upcast_ref(), &meter, &vol, sink.upcast_ref()])
            .unwrap();
        gst::Element::link_many([src.upcast_ref(), &meter, &vol, sink.upcast_ref()]).unwrap();

        let status = StatusHandle::default();
        let h = LoudnessHandle::new(vol.clone(), status.clone(), 2, RATE as u32);
        if let Some(s) = settings {
            h.apply(s).unwrap();
        }
        let ld = h.clone();
        vol.static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data {
                    ld.process_buffer(buf.make_mut());
                }
                gst::PadProbeReturn::Ok
            });
        if let Some(n) = nan_chunk {
            // Injected after the meter, so only the normalizer sees the bad samples.
            let count = AtomicUsize::new(0);
            vol.static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                    if count.fetch_add(1, Ordering::SeqCst) == n {
                        if let Some(gst::PadProbeData::Buffer(buf)) = &mut info.data {
                            let mut map = buf.make_mut().map_writable().unwrap();
                            map.as_mut_slice()[..4].copy_from_slice(&f32::NAN.to_le_bytes());
                        }
                    }
                    gst::PadProbeReturn::Ok
                });
        }
        let ld = h.clone();
        pipeline.bus().unwrap().set_sync_handler(move |_, msg| {
            if let gst::MessageView::Element(e) = msg.view() {
                if let Some(s) = e.structure() {
                    if ld.on_element_message(s) {
                        return gst::BusSyncReply::Drop;
                    }
                }
            }
            gst::BusSyncReply::Pass
        });
        pipeline.set_state(gst::State::Playing).unwrap();

        let frames = input.len() / 2;
        let mut chunks_in = 0;
        let mut start = 0;
        while start < frames {
            let end = (start + CHUNK).min(frames);
            let bytes: Vec<u8> = input[start * 2..end * 2]
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect();
            let mut b = gst::Buffer::from_mut_slice(bytes);
            {
                let b = b.get_mut().unwrap();
                b.set_pts(gst::ClockTime::from_nseconds(pts(start)));
                b.set_duration(gst::ClockTime::from_nseconds(pts(end) - pts(start)));
            }
            src.push_buffer(b).unwrap();
            chunks_in += 1;
            start = end;
        }
        src.end_of_stream().unwrap();

        let mut out = Vec::new();
        let mut times = Vec::new();
        while let Some(s) = sink.try_pull_sample(gst::ClockTime::from_seconds(20)) {
            let b = s.buffer().unwrap();
            times.push((
                b.pts().unwrap().nseconds(),
                b.duration().unwrap().nseconds(),
            ));
            let map = b.map_readable().unwrap();
            out.extend(
                map.as_slice()
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])),
            );
        }
        let volume_end = vol.property::<f64>("volume");
        pipeline.set_state(gst::State::Null).unwrap();
        (
            Run {
                out,
                times,
                chunks_in,
                volume_end,
            },
            h,
            status,
        )
    }

    fn assert_contiguous(r: &Run) {
        assert_eq!(r.times.len(), r.chunks_in, "buffers lost");
        for w in r.times.windows(2) {
            assert_eq!(w[0].0 + w[0].1, w[1].0, "gap in buffer timestamps");
        }
    }

    fn on() -> LoudnessSettings {
        LoudnessSettings {
            enabled: true,
            ..LoudnessSettings::default()
        }
    }

    #[test]
    fn off_is_bit_exact_shifted_by_latency() {
        let input = sine(0.5, 3.0);
        let (r, h, _) = run(None, &input, None);
        assert_contiguous(&r);
        assert!(!h.state().enabled);
        assert_eq!(r.volume_end, 1.0);
        let d = h.latency_frames() * 2;
        assert_eq!(r.out.len(), input.len());
        assert!(r.out[..d].iter().all(|x| *x == 0.0));
        assert!(
            r.out[d..] == input[..input.len() - d],
            "off changed samples"
        );
        let m = h.state().measured;
        assert!(m.short_term_lufs.is_some() && m.true_peak_dbtp.is_some());
    }

    #[test]
    fn on_moves_level_towards_target_without_gaps() {
        // About -37 LUFS against the -23 LUFS R128 target: the gain must rise.
        let input = sine(0.02, 20.0);
        let (r, h, _) = run(Some(on()), &input, None);
        assert_contiguous(&r);
        assert!(h.state().enabled);
        assert!(h.fault().is_none());
        assert!(r.volume_end > 1.5, "gain did not rise: {}", r.volume_end);
        let sec = RATE * 2;
        let first = rms(&r.out[sec..2 * sec]);
        let last = rms(&r.out[r.out.len() - sec..]);
        assert!(last > first * 1.5, "level {first} -> {last}");
    }

    #[test]
    fn fault_falls_back_to_pass_through_and_flow_continues() {
        let input = sine(0.1, 4.0);
        let nan_chunk = 50;
        let (r, h, status) = run(Some(on()), &input, Some(nan_chunk));
        assert_contiguous(&r);
        assert!(h.fault().is_some());
        assert!(!h.state().enabled);
        assert_eq!(r.volume_end, 1.0);
        let ev = status.snapshot().events;
        assert_eq!(
            ev.iter()
                .filter(|e| e.kind == EventKind::LoudnessFault)
                .count(),
            1
        );
        // Well after the fault the output is the delayed input again.
        let d = h.latency_frames() * 2;
        let from = (nan_chunk + 5) * CHUNK * 2;
        assert!(r.out[from..] == input[from - d..input.len() - d]);
        // A new PUT clears the fault.
        assert!(h.apply(on()).unwrap().enabled);
        assert!(h.fault().is_none());
    }
}
