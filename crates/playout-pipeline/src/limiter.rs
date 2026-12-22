//! Look-ahead true-peak limiter (ADR 0002 §3, issue #16).
//!
//! The spike (#14) showed that `rglimiter` is a sample-peak soft clipper that cannot hold a
//! dBTP ceiling, so this is a small dedicated limiter. It is pure Rust (no GStreamer types)
//! and works in place on interleaved F32 frames, so the program pipeline can run it from a
//! buffer pad probe without relinking pads or changing timestamps, size, rate or layout.
//!
//! Signal flow per frame:
//! 1. Detection: 4x oversampled peak (windowed-sinc polyphase interpolator, the spike's
//!    meter) over all channels gives the gain needed to stay under the ceiling.
//! 2. Envelope: sliding minimum over the attack window, one-pole release (~80 ms), then a box
//!    filter over the same window. The box filter of a sliding minimum never exceeds the
//!    required gain at the peak, so the attack is fast but has no step.
//! 3. The audio is delayed by a constant look-ahead (~1.3 ms at 48 kHz) and the linked gain
//!    (same for all channels) is applied.
//!
//! The look-ahead delay is always active, also when the limiter is disabled, so switching
//! on and off never changes the stream length or timing. Disabled output is the bit-exact
//! input shifted by [`TruePeakLimiter::latency_frames`]. Switching crossfades the gain in or
//! out over ~10 ms; once fully off, samples are copied without any arithmetic.

use std::f64::consts::PI;

/// Taps per polyphase branch of the 4x interpolator.
const TAPS: usize = 32;
/// Oversampling factor.
const OS: usize = 4;
/// Group delay of the interpolator in input frames: the window ending at frame `n` yields
/// the interpolated values in `[n - INTERP_DELAY, n - INTERP_DELAY + 1)`.
const INTERP_DELAY: usize = TAPS / 2;
/// Attack window (sliding minimum and box filter) at 48 kHz, in frames (1 ms).
const ATTACK_FRAMES_48K: usize = 48;
/// Release time constant.
const RELEASE_S: f64 = 0.080;
/// Crossfade time when switching on or off.
const SWITCH_S: f64 = 0.010;
/// Detection headroom: 4x oversampling can under-read the true peak slightly.
const DETECT_MARGIN_DB: f64 = 0.3;

/// What one call to [`TruePeakLimiter::process`] saw.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProcessReport {
    /// A NaN or infinite sample was seen in the input (ADR 0002 §5 fault condition).
    pub non_finite: bool,
    /// Lowest gain applied in this block (1.0 = no reduction).
    pub min_gain: f64,
}

/// Look-ahead true-peak limiter for interleaved F32 audio.
#[derive(Debug, Clone)]
pub struct TruePeakLimiter {
    channels: usize,
    phases: Vec<[f64; TAPS]>,
    /// Detector history per channel (last `TAPS` frames), ring indexed by `hist_pos`.
    history: Vec<[f64; TAPS]>,
    hist_pos: usize,
    /// Required gain for the previous detection interval (covers both sides of a sample).
    prev_req: f64,
    attack: usize,
    /// Sliding-minimum window of required gains.
    req_ring: Vec<f64>,
    /// Box-filter window of released gains.
    box_ring: Vec<f64>,
    ring_pos: usize,
    released: f64,
    release_coeff: f64,
    /// Audio delay line, `latency` frames, interleaved.
    delay: Vec<f32>,
    delay_pos: usize,
    latency: usize,
    ceiling: f64,
    enabled: bool,
    mix: f64,
    mix_step: f64,
}

/// 4x polyphase interpolator (Blackman-windowed sinc, cutoff at the input Nyquist),
/// each branch normalised to unity DC gain. Same design as the spike meter.
fn interpolator() -> Vec<[f64; TAPS]> {
    let n = OS * TAPS;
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
    for p in phases.iter_mut() {
        let s: f64 = p.iter().sum();
        if s.abs() > 1e-12 {
            for c in p.iter_mut() {
                *c /= s;
            }
        }
    }
    phases
}

/// dBTP to linear amplitude.
pub fn dbtp_to_linear(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

impl TruePeakLimiter {
    /// New limiter, disabled. `channels` and `rate` are clamped to at least 1.
    pub fn new(channels: usize, rate: u32, ceiling_dbtp: f64) -> Self {
        let channels = channels.max(1);
        let rate = rate.max(1) as f64;
        let attack = ((ATTACK_FRAMES_48K as f64 * rate / 48_000.0).round() as usize).max(1);
        let latency = INTERP_DELAY + attack - 1;
        let mut l = TruePeakLimiter {
            channels,
            phases: interpolator(),
            history: vec![[0.0; TAPS]; channels],
            hist_pos: 0,
            prev_req: 1.0,
            attack,
            req_ring: vec![1.0; attack],
            box_ring: vec![1.0; attack],
            ring_pos: 0,
            released: 1.0,
            release_coeff: 1.0 - (-1.0 / (RELEASE_S * rate)).exp(),
            delay: vec![0.0; latency.max(1) * channels],
            delay_pos: 0,
            latency,
            ceiling: 1.0,
            enabled: false,
            mix: 0.0,
            mix_step: 1.0 / (SWITCH_S * rate).max(1.0),
        };
        l.set_ceiling_dbtp(ceiling_dbtp);
        l
    }

    /// Constant delay in frames between input and output (also when disabled).
    pub fn latency_frames(&self) -> usize {
        self.latency
    }

    /// Set the true-peak ceiling; non-finite values are ignored.
    pub fn set_ceiling_dbtp(&mut self, db: f64) {
        if db.is_finite() {
            self.ceiling = dbtp_to_linear(db - DETECT_MARGIN_DB);
        }
    }

    /// Switch gain reduction on or off (crossfaded; the delay stays).
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
    }

    /// Whether gain reduction is requested.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Hard switch to pass-through and clear the detector (fault fallback, ADR 0002 §5).
    /// The delay line is kept so the output stays continuous.
    pub fn bypass_now(&mut self) {
        self.enabled = false;
        self.mix = 0.0;
        for h in self.history.iter_mut() {
            *h = [0.0; TAPS];
        }
        self.prev_req = 1.0;
        self.req_ring.iter_mut().for_each(|g| *g = 1.0);
        self.box_ring.iter_mut().for_each(|g| *g = 1.0);
        self.released = 1.0;
    }

    /// Required gain for the newest detection interval.
    fn detect(&mut self) -> f64 {
        let mut peak = 0.0f64;
        for ch in self.history.iter() {
            for p in self.phases.iter() {
                // Oldest sample first: ring position `hist_pos` is the oldest after the write.
                let mut y = 0.0;
                for (i, c) in p.iter().rev().enumerate() {
                    y += ch[(self.hist_pos + i) % TAPS] * c;
                }
                peak = peak.max(y.abs());
            }
        }
        if peak > self.ceiling {
            self.ceiling / peak
        } else {
            1.0
        }
    }

    /// Process interleaved frames in place. A trailing partial frame is left untouched.
    pub fn process(&mut self, samples: &mut [f32]) -> ProcessReport {
        let mut report = ProcessReport {
            non_finite: false,
            min_gain: 1.0,
        };
        let ch = self.channels;
        for frame in samples.chunks_mut(ch) {
            if frame.len() != ch {
                break;
            }
            // Detector input (sanitised so a NaN cannot poison the state).
            for (c, x) in frame.iter().enumerate() {
                let v = if x.is_finite() {
                    *x as f64
                } else {
                    report.non_finite = true;
                    0.0
                };
                self.history[c][self.hist_pos] = v;
            }
            self.hist_pos = (self.hist_pos + 1) % TAPS;
            let req_now = self.detect();
            let req = req_now.min(self.prev_req);
            self.prev_req = req_now;

            // Sliding minimum over the attack window.
            self.req_ring[self.ring_pos] = req;
            let held = self.req_ring.iter().fold(1.0f64, |m, g| m.min(*g));
            // Release: follow down instantly, up with a one-pole.
            self.released = if held < self.released {
                held
            } else {
                self.released + (held - self.released) * self.release_coeff
            };
            self.box_ring[self.ring_pos] = self.released;
            self.ring_pos = (self.ring_pos + 1) % self.attack;
            let gain = self.box_ring.iter().sum::<f64>() / self.attack as f64;

            // Crossfade between pass-through and limited output.
            let target = if self.enabled { 1.0 } else { 0.0 };
            if self.mix < target {
                self.mix = (self.mix + self.mix_step).min(1.0);
            } else if self.mix > target {
                self.mix = (self.mix - self.mix_step).max(0.0);
            }

            // Delay line swap and gain.
            if self.latency == 0 {
                continue;
            }
            let base = self.delay_pos * ch;
            let g = 1.0 - self.mix + self.mix * gain;
            if self.mix > 0.0 {
                report.min_gain = report.min_gain.min(g);
            }
            for (c, x) in frame.iter_mut().enumerate() {
                let delayed = std::mem::replace(&mut self.delay[base + c], *x);
                *x = if self.mix == 0.0 {
                    delayed
                } else {
                    (delayed as f64 * g) as f32
                };
            }
            self.delay_pos = (self.delay_pos + 1) % self.latency;
        }
        report
    }
}

/// True peak (linear) of interleaved audio with the same 4x meter, for tests and checks.
pub fn true_peak(samples: &[f32], channels: usize) -> f64 {
    let channels = channels.max(1);
    let phases = interpolator();
    let mut peak = 0.0f64;
    for c in 0..channels {
        let ch: Vec<f64> = samples
            .iter()
            .skip(c)
            .step_by(channels)
            .map(|&x| x as f64)
            .collect();
        peak = ch.iter().fold(peak, |m, x| m.max(x.abs()));
        for k in 0..ch.len().saturating_sub(TAPS) {
            let win = &ch[k..k + TAPS];
            for p in phases.iter() {
                let y: f64 = win.iter().zip(p.iter().rev()).map(|(x, c)| x * c).sum();
                peak = peak.max(y.abs());
            }
        }
    }
    peak
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn db(x: f64) -> f64 {
        20.0 * x.max(1e-12).log10()
    }

    fn stereo(mono: &[f64]) -> Vec<f32> {
        mono.iter().flat_map(|&x| [x as f32, -(x as f32)]).collect()
    }

    fn sine(freq: f64, amp: f64, secs: f64, phase: f64) -> Vec<f64> {
        let n = (RATE as f64 * secs) as usize;
        (0..n)
            .map(|i| amp * (2.0 * PI * freq * i as f64 / RATE as f64 + phase).sin())
            .collect()
    }

    fn square_bursts(amp: f64, secs: f64) -> Vec<f64> {
        let n = (RATE as f64 * secs) as usize;
        let r = RATE as usize;
        (0..n)
            .map(|i| {
                let on = (i / (r / 20)) % 2 == 0;
                let half = (i / (r / 2000)) % 2 == 0;
                match (on, half) {
                    (false, _) => 0.0,
                    (true, true) => amp,
                    (true, false) => -amp,
                }
            })
            .collect()
    }

    /// Run in odd-sized blocks to exercise block boundaries.
    fn run(l: &mut TruePeakLimiter, input: &[f32]) -> (Vec<f32>, bool) {
        let mut out = input.to_vec();
        let mut nf = false;
        for block in out.chunks_mut(2 * 997) {
            nf |= l.process(block).non_finite;
        }
        (out, nf)
    }

    #[test]
    fn disabled_is_bit_exact_delayed() {
        let mut l = TruePeakLimiter::new(2, RATE, -1.0);
        let input = stereo(&sine(997.0, 1.7, 0.5, 0.3));
        let (out, nf) = run(&mut l, &input);
        assert!(!nf);
        let d = l.latency_frames() * 2;
        assert!(out[..d].iter().all(|x| *x == 0.0));
        assert_eq!(&out[d..], &input[..input.len() - d]);
    }

    #[test]
    fn latency_is_about_1_3_ms() {
        let l = TruePeakLimiter::new(2, RATE, -1.0);
        let ms = l.latency_frames() as f64 * 1000.0 / RATE as f64;
        assert!((1.0..=1.5).contains(&ms), "{ms} ms");
    }

    #[test]
    fn holds_ceiling_on_hot_signals() {
        for ceiling in [-1.0, -2.0] {
            let signals = [
                ("fs/4 +6 dB", sine(12_000.0, 2.0, 1.0, PI / 4.0)),
                ("11 kHz +9 dB", sine(11_000.0, 2.8, 1.0, 0.0)),
                ("997 Hz +12 dB", sine(997.0, 4.0, 1.0, 0.0)),
                ("square bursts", square_bursts(3.0, 1.0)),
            ];
            for (name, sig) in signals {
                let mut l = TruePeakLimiter::new(2, RATE, ceiling);
                l.set_enabled(true);
                let input = stereo(&sig);
                let (out, _) = run(&mut l, &input);
                // Skip the switch-on crossfade.
                let skip = (RATE as usize / 50) * 2;
                let tp = db(true_peak(&out[skip..], 2));
                assert!(tp <= ceiling + 0.05, "{name}: {tp:.2} dBTP > {ceiling}");
            }
        }
    }

    #[test]
    fn quiet_signal_untouched_when_enabled() {
        let mut l = TruePeakLimiter::new(2, RATE, -1.0);
        l.set_enabled(true);
        let input = stereo(&sine(440.0, 0.25, 0.5, 0.0));
        let (out, _) = run(&mut l, &input);
        let d = l.latency_frames() * 2;
        for (a, b) in out[d..].iter().zip(&input[..input.len() - d]) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn releases_after_peak() {
        let mut l = TruePeakLimiter::new(2, RATE, -1.0);
        l.set_enabled(true);
        let mut sig = sine(1000.0, 3.0, 0.2, 0.0);
        sig.extend(sine(1000.0, 0.3, 1.0, 0.0));
        let input = stereo(&sig);
        let (out, _) = run(&mut l, &input);
        // 0.8 s after the loud part (10 release time constants) the gain is back to ~1.
        let at = (RATE as usize) * 2;
        let a = out[at - 2000..at]
            .iter()
            .fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(a > 0.29, "{a}");
    }

    #[test]
    fn non_finite_reported_and_state_stays_sane() {
        let mut l = TruePeakLimiter::new(2, RATE, -1.0);
        l.set_enabled(true);
        let mut input = stereo(&sine(440.0, 0.25, 0.1, 0.0));
        input[100] = f32::NAN;
        input[101] = f32::INFINITY;
        let (_, nf) = run(&mut l, &input);
        assert!(nf);
        l.bypass_now();
        let clean = stereo(&sine(440.0, 0.25, 0.1, 0.0));
        let (out, nf) = run(&mut l, &clean);
        assert!(!nf);
        let d = l.latency_frames() * 2;
        assert_eq!(&out[d..], &clean[..clean.len() - d]);
    }

    #[test]
    fn switching_is_gradual_and_returns_bit_exact() {
        let mut l = TruePeakLimiter::new(2, RATE, -1.0);
        let input = stereo(&sine(997.0, 2.0, 0.3, 0.0));
        let mut out = input.clone();
        let half = input.len() / 2;
        l.set_enabled(true);
        l.process(&mut out[..half]);
        l.set_enabled(false);
        l.process(&mut out[half..]);
        // 10 ms after switching off, the output is the delayed input again.
        let d = l.latency_frames() * 2;
        let from = half + (RATE as usize / 50) * 2;
        assert_eq!(&out[from..], &input[from - d..input.len() - d]);
        // No step larger than the signal could make on its own.
        let max_step = out
            .windows(4)
            .map(|w| (w[2] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 1.0, "{max_step}");
    }

    #[test]
    fn mono_and_odd_rates_do_not_panic() {
        let mut l = TruePeakLimiter::new(1, 44_100, 0.0);
        l.set_enabled(true);
        let mut buf = vec![1.5f32; 4096 + 1];
        l.process(&mut buf);
        let mut z = TruePeakLimiter::new(0, 0, f64::NAN);
        z.process(&mut []);
    }
}
