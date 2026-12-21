//! Issue #14 spike (ADR 0002 §3, open question 1): does `rglimiter` hold a true-peak ceiling?
//!
//! F32LE 48 kHz stereo signals with inter-sample peaks are driven well above full scale through
//! `appsrc ! rglimiter ! appsink`. The output true peak is measured with 4x oversampling as in
//! ITU-R BS.1770-4 Annex 2 (own windowed-sinc polyphase interpolator, not the table coefficients).
//!
//! `rglimiter` has no threshold property: it is a memoryless soft clipper that leaves |x| <= 0.5
//! untouched and maps |x| > 0.5 to `0.5 + 0.5 * tanh((|x| - 0.5) / 0.5)`, so the sample peak
//! approaches 1.0 (0 dBFS); in F32 it rounds to exactly 1.0 for large inputs. That fixed 0 dBFS sample-peak ceiling is what it
//! "gives"; there is no way to set -1 dBTP (R128) or -2 dBTP (A/85).
//!
//! The test prints the measured dBTP per signal and asserts only what is robust: the meter is
//! correct on a known signal, the pipeline processes every sample, and the sample peak is <= 1.0.
//! Whether the true peak stays under 0 dBTP is recorded, not asserted.
// Newer clippy suggests std APIs newer than our MSRV (1.87).
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::f64::consts::PI;

const RATE: usize = 48_000;
const CHANNELS: usize = 2;
const CHUNK_FRAMES: usize = 1024;

/// Taps per polyphase branch of the 4x interpolator (total 4 * TAPS).
const TAPS: usize = 32;
const OS: usize = 4;

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-12).log10()
}

/// 4x polyphase interpolator: windowed sinc (Blackman), cutoff at the original Nyquist.
/// Returns `OS` branches of `TAPS` coefficients each; branch 0 is (almost) a unit impulse.
fn interpolator() -> Vec<[f64; TAPS]> {
    let n = OS * TAPS;
    // Integer centre so the branches sit at fractional delays 0, 1/4, 1/2 and 3/4.
    let centre = (n / 2) as f64;
    let mut h = vec![0.0f64; n];
    for (i, c) in h.iter_mut().enumerate() {
        let t = (i as f64 - centre) / OS as f64;
        let sinc = if t.abs() < 1e-12 {
            1.0
        } else {
            (PI * t).sin() / (PI * t)
        };
        let w = 0.42 - 0.5 * (2.0 * PI * i as f64 / n as f64).cos()
            + 0.08 * (4.0 * PI * i as f64 / n as f64).cos();
        *c = sinc * w;
    }
    let mut phases = vec![[0.0f64; TAPS]; OS];
    for (i, c) in h.iter().enumerate() {
        phases[i % OS][i / OS] = *c;
    }
    // Normalise each branch to unity DC gain so a full-scale DC reads 0 dBTP.
    for p in phases.iter_mut() {
        let s: f64 = p.iter().sum();
        for c in p.iter_mut() {
            *c /= s;
        }
    }
    phases
}

/// True peak (linear) of one channel: max |x| over the 4x oversampled signal and the samples.
fn true_peak(ch: &[f64], phases: &[[f64; TAPS]]) -> f64 {
    let mut peak = ch.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    for k in 0..ch.len().saturating_sub(TAPS) {
        let win = &ch[k..k + TAPS];
        for p in phases {
            let y: f64 = win.iter().zip(p.iter().rev()).map(|(x, c)| x * c).sum();
            peak = peak.max(y.abs());
        }
    }
    peak
}

fn deinterleave(samples: &[f32]) -> Vec<Vec<f64>> {
    (0..CHANNELS)
        .map(|c| {
            samples
                .iter()
                .skip(c)
                .step_by(CHANNELS)
                .map(|&x| x as f64)
                .collect()
        })
        .collect()
}

fn tp_all(samples: &[f32], phases: &[[f64; TAPS]]) -> f64 {
    deinterleave(samples)
        .iter()
        .map(|c| true_peak(c, phases))
        .fold(0.0, f64::max)
}

fn sp_all(samples: &[f32]) -> f64 {
    samples.iter().fold(0.0f64, |m, &x| m.max(x.abs() as f64))
}

/// Mono signal to stereo; the right channel is inverted (the soft clipper is odd-symmetric,
/// so both channels must show the same peaks).
fn stereo(mono: &[f64]) -> Vec<f32> {
    mono.iter().flat_map(|&x| [x as f32, -(x as f32)]).collect()
}

/// Sine at fs/4 with a 45 degree phase: every sample sits at +-0.707 A, the true peak A is
/// exactly between samples (sample peak is 3 dB under the true peak).
fn sine_fs4(amp: f64, secs: f64) -> Vec<f64> {
    let n = (RATE as f64 * secs) as usize;
    (0..n)
        .map(|i| amp * (2.0 * PI * 0.25 * i as f64 + PI / 4.0).sin())
        .collect()
}

/// Sine at 11 kHz (not phase-locked to fs): inter-sample peaks drift through all positions.
fn sine(freq: f64, amp: f64, secs: f64) -> Vec<f64> {
    let n = (RATE as f64 * secs) as usize;
    (0..n)
        .map(|i| amp * (2.0 * PI * freq * i as f64 / RATE as f64).sin())
        .collect()
}

/// 1 kHz square bursts (50 ms on, 50 ms off): after clipping, flat tops with sharp edges.
fn square_bursts(amp: f64, secs: f64) -> Vec<f64> {
    let n = (RATE as f64 * secs) as usize;
    (0..n)
        .map(|i| {
            let on = (i / (RATE / 20)) % 2 == 0;
            let half = (i / (RATE / 2000)) % 2 == 0;
            match (on, half) {
                (false, _) => 0.0,
                (true, true) => amp,
                (true, false) => -amp,
            }
        })
        .collect()
}

/// Two-sample impulse doublets (+a, +a) followed by (-a, -a) every 10 ms: the band-limited
/// reconstruction overshoots between the two equal samples.
fn doublets(amp: f64, secs: f64) -> Vec<f64> {
    let n = (RATE as f64 * secs) as usize;
    let mut v = vec![0.0; n];
    let period = RATE / 100;
    let mut i = period;
    while i + 4 < n {
        v[i] = amp;
        v[i + 1] = amp;
        v[i + 2] = -amp;
        v[i + 3] = -amp;
        i += period;
    }
    v
}

/// Run interleaved F32 stereo through `appsrc ! rglimiter ! appsink` and return the output.
fn run_rglimiter(input: &[f32]) -> Vec<f32> {
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", RATE as i32)
        .field("channels", CHANNELS as i32)
        .field("channel-mask", gst::Bitmask::new(0x3))
        .build();
    let src = gst_app::AppSrc::builder()
        .caps(&caps)
        .format(gst::Format::Time)
        .is_live(false)
        .build();
    let lim = gst::ElementFactory::make("rglimiter").build().unwrap();
    let sink = gst_app::AppSink::builder().sync(false).build();
    let pipeline = gst::Pipeline::new();
    pipeline
        .add_many([src.upcast_ref(), &lim, sink.upcast_ref()])
        .unwrap();
    gst::Element::link_many([src.upcast_ref(), &lim, sink.upcast_ref()]).unwrap();
    pipeline.set_state(gst::State::Playing).unwrap();

    let frame_bytes = 4 * CHANNELS;
    let mut frames_done = 0u64;
    for chunk in input.chunks(CHUNK_FRAMES * CHANNELS) {
        let bytes: Vec<u8> = chunk.iter().flat_map(|x| x.to_le_bytes()).collect();
        let frames = (bytes.len() / frame_bytes) as u64;
        let mut buf = gst::Buffer::from_mut_slice(bytes);
        {
            let b = buf.get_mut().unwrap();
            b.set_pts(gst::ClockTime::from_nseconds(
                frames_done * 1_000_000_000 / RATE as u64,
            ));
            b.set_duration(gst::ClockTime::from_nseconds(
                frames * 1_000_000_000 / RATE as u64,
            ));
        }
        frames_done += frames;
        src.push_buffer(buf).unwrap();
    }
    src.end_of_stream().unwrap();

    let mut out: Vec<f32> = Vec::with_capacity(input.len());
    while let Ok(sample) = sink.pull_sample() {
        let map = sample.buffer().unwrap().map_readable().unwrap();
        out.extend(
            map.as_slice()
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        );
    }
    let bus = pipeline.bus().unwrap();
    let err = bus.pop_filtered(&[gst::MessageType::Error]);
    pipeline.set_state(gst::State::Null).unwrap();
    assert!(err.is_none(), "pipeline error: {err:?}");
    out
}

#[test]
fn meter_reads_inter_sample_peak() {
    // Own-code check, no GStreamer: the fs/4 sine at 45 degrees has sample peak -3.01 dB under
    // its true peak; the 4x meter must find (close to) the true peak.
    let phases = interpolator();
    let x = stereo(&sine_fs4(0.5, 0.2));
    let sp = db(sp_all(&x));
    let tp = db(tp_all(&x, &phases));
    eprintln!("meter check: sample peak {sp:.2} dBFS, true peak {tp:.2} dBTP (expect -6.02)");
    assert!((sp - (-9.03)).abs() < 0.05, "sample peak {sp}");
    assert!((tp - (-6.02)).abs() < 0.1, "true peak {tp}");
}

#[test]
fn rglimiter_true_peak() {
    gst::init().unwrap();
    if gst::ElementFactory::find("rglimiter").is_none() {
        eprintln!("skipping: rglimiter (gst-plugins-good replaygain) not available");
        return;
    }
    let phases = interpolator();
    let signals: Vec<(&str, Vec<f64>)> = vec![
        ("sine fs/4 45deg +12 dBTP", sine_fs4(4.0, 1.0)),
        ("sine fs/4 45deg +3 dBTP", sine_fs4(1.41, 1.0)),
        ("sine 11 kHz +12 dBFS", sine(11_000.0, 4.0, 1.0)),
        ("sine 997 Hz +12 dBFS", sine(997.0, 4.0, 1.0)),
        ("square 1 kHz bursts +12 dBFS", square_bursts(4.0, 1.0)),
        ("impulse doublets +12 dBFS", doublets(4.0, 1.0)),
        ("full-scale DC-ish +40 dBFS", vec![100.0; RATE / 10]),
    ];
    let mut worst_tp = f64::MIN;
    for (name, mono) in &signals {
        let input = stereo(mono);
        let out = run_rglimiter(&input);
        assert_eq!(out.len(), input.len(), "{name}: rglimiter dropped samples");
        let in_tp = db(tp_all(&input, &phases));
        let sp_lin = sp_all(&out);
        let sp = db(sp_lin);
        let tp = db(tp_all(&out, &phases));
        worst_tp = worst_tp.max(tp);
        eprintln!(
            "{name:32} in {in_tp:+6.2} dBTP -> out sample peak {sp:+6.2} dBFS, true peak {tp:+6.2} dBTP ({})",
            if tp <= 0.005 { "holds 0 dBTP" } else { "OVER 0 dBTP" }
        );
        assert!(
            sp_lin <= 1.0,
            "{name}: sample peak {sp_lin} not limited to full scale"
        );
    }
    eprintln!(
        "worst output true peak {worst_tp:+.2} dBTP; vs R128 -1 dBTP: {:+.2} dB, vs A/85 -2 dBTP: {:+.2} dB",
        worst_tp + 1.0,
        worst_tp + 2.0
    );
}
