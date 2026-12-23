//! Leaky-bucket model of the signalled CBR HRD (ITU-T H.264 Annex C) behind the filler probe on the
//! program encoder output (issue #29). No GStreamer in here, so the arithmetic is unit-tested on its own.
//!
//! The decoder-side CPB fills at the HRD bit rate `R` from the start and every access unit (all Annex B
//! bytes: AUD, SPS/PPS, SEI, slices, filler) is removed at its decode time. CBR (`cbr_flag = 1`) means the
//! buffer may neither underflow (a picture not completely delivered at its removal time) nor overflow
//! (more than `B` bits waiting just before a removal). [`CbrBucket`] follows that bucket for the stream
//! actually sent and corrects it in two ways only:
//!
//! * **Overflow**: when the bucket would exceed `B` at the next removal, a filler data NAL unit with the
//!   excess is appended to the current picture. Nothing is padded before that, so the small P pictures
//!   x264 sends after an IDR to refill its buffer stay small and the CPB refills.
//! * **Bytes x264 does not count** (e.g. what `h264parse config-interval=-1` and start-code rewriting add):
//!   x264 only emits filler when *its own* bucket is full, so a picture carrying x264 filler marks a full
//!   bucket. If the real bucket is lower at that point, the difference is dropped from that filler.
//!   Without this the extra bytes accumulate and a long run underflows.
//!
//! Because the bucket stays within `[0, B]`, the long-term rate is exactly `R`.

/// Smallest filler data NAL unit: start code (4) + header (1) + trailing bits (1).
pub(crate) const FILLER_MIN: usize = 6;

/// Initial CPB fullness as a fraction of `B`, in per mille. x264's default `vbv-init` is 0.9 (program.rs does
/// not set it), and the first buffering-period SEI signals that fill as `initial_cpb_removal_delay`.
pub(crate) const X264_VBV_INIT_PERMILLE: u64 = 900;

/// A timestamp step larger than this is a timeline discontinuity, not a frame interval: the model restarts.
const MAX_STEP_NS: u64 = 1_000_000_000;

/// Fixed point: bucket levels are held in bits * 1e9, so `R [bit/s] * dt [ns]` is exact.
const NS: i128 = 1_000_000_000;

fn bits(bytes: usize) -> i128 {
    bytes as i128 * 8 * NS
}

/// Leaky bucket of the signalled CBR HRD, driven once per access unit in decode order:
/// [`arrive`](Self::arrive), then [`shrink`](Self::shrink) (x264 filler to drop, if any), then
/// [`remove`](Self::remove) with the final size (returns the filler to append).
#[derive(Debug, Clone)]
pub(crate) struct CbrBucket {
    rate: i128,
    /// Highest allowed fullness just before a removal: `B` minus a rounding margin (see [`CbrBucket::new`]).
    target: i128,
    init: i128,
    frame_ns: u64,
    /// Fullness right after the last removal (None: no picture since the start or a discontinuity).
    after: Option<i128>,
    last_ts: Option<u64>,
    /// Fullness just before the removal of the current picture.
    before: i128,
}

impl CbrBucket {
    /// `rate_bps` and `cpb_bits` as signalled in the SPS HRD, `init_bits` the fullness before the first
    /// removal, `frame_ns` the nominal picture interval (used to look ahead to the next removal).
    ///
    /// The target stays one 90 kHz tick of arrival plus one byte under `B`: the receiver sees decode times
    /// rounded to 90 kHz (the TS DTS), and filler comes in whole bytes.
    pub(crate) fn new(rate_bps: u64, cpb_bits: u64, init_bits: u64, frame_ns: u64) -> Self {
        let rate = rate_bps as i128;
        let margin = (rate + 89_999) / 90_000 + 8;
        let cpb = cpb_bits as i128;
        let target = (cpb - margin).max(0) * NS;
        let init = (init_bits as i128).min(cpb) * NS;
        Self {
            rate,
            target,
            init: init.min(target),
            frame_ns: frame_ns.max(1),
            after: None,
            last_ts: None,
            before: init.min(target),
        }
    }

    /// Start of an access unit with decode timestamp `ts_ns` (None: assume one nominal interval). Adds what
    /// arrived since the previous removal. Returns true if the model (re)started (first picture, timestamp
    /// going backwards or jumping by more than [`MAX_STEP_NS`]).
    pub(crate) fn arrive(&mut self, ts_ns: Option<u64>) -> bool {
        let step = match (self.last_ts, ts_ns) {
            (Some(a), Some(b)) => b.checked_sub(a).filter(|d| *d <= MAX_STEP_NS),
            _ => Some(self.frame_ns),
        };
        self.last_ts = ts_ns.or_else(|| self.last_ts.map(|t| t.saturating_add(self.frame_ns)));
        match (self.after, step) {
            (Some(after), Some(dt)) => {
                self.before = after + self.rate * dt as i128;
                false
            }
            _ => {
                self.before = self.init;
                true
            }
        }
    }

    /// Bytes to drop from the x264 filler of the current picture (`size` bytes, `run` droppable 0xFF filler
    /// bytes; `run` = 0 when it carries no filler). Only a picture with x264 filler marks a full encoder
    /// bucket; this lifts the real bucket back to the target at the next removal, never above it.
    pub(crate) fn shrink(&self, size: usize, run: usize) -> usize {
        if run == 0 {
            return 0;
        }
        let at_next = self.before - bits(size) + self.rate * self.frame_ns as i128;
        let short = self.target - at_next;
        if short <= 0 {
            return 0;
        }
        usize::try_from(short / (8 * NS)).map_or(run, |b| b.min(run))
    }

    /// Removes the current picture (final size, after any shrink) and returns the size of a filler data NAL
    /// unit to append to it (0: none, else at least [`FILLER_MIN`]) so that the bucket does not exceed the
    /// target at the next removal. The appended bytes are accounted. Never pads below an empty bucket.
    pub(crate) fn remove(&mut self, size: usize) -> usize {
        let mut after = self.before - bits(size);
        let excess = after + self.rate * self.frame_ns as i128 - self.target;
        let mut add = 0usize;
        if excess > 0 {
            let want = (excess + 8 * NS - 1) / (8 * NS);
            let room = (after / (8 * NS)).max(0);
            let n = want.max(FILLER_MIN as i128).min(room);
            if n >= FILLER_MIN as i128 {
                add = usize::try_from(n).unwrap_or(0);
                after -= bits(add);
            }
        }
        self.after = Some(after);
        add
    }

    /// Fullness just before the removal of the current picture, in bits (for tests and logs).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn before_bits(&self) -> f64 {
        self.before as f64 / NS as f64
    }
}

/// Position and length of the run of 0xFF bytes in the filler data NAL unit (type 12) of an access
/// unit, i.e. the bytes that can be dropped without touching the picture.
pub(crate) fn filler_run(d: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i + 4 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 && d[i + 3] & 0x1F == 12 {
            let from = i + 4;
            let n = d[from..].iter().take_while(|b| **b == 0xFF).count();
            return (n > 0).then_some((from, n));
        }
        i += 1;
    }
    None
}

/// A filler data NAL unit of exactly `total` bytes (at least [`FILLER_MIN`]): 4-byte start code, header
/// 0x0C, 0xFF bytes, rbsp trailing bits.
pub(crate) fn filler_nal(total: usize) -> Vec<u8> {
    let total = total.max(FILLER_MIN);
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&[0, 0, 0, 1, 0x0C]);
    v.resize(total - 1, 0xFF);
    v.push(0x80);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: u64 = 4_000_000;
    const B: u64 = 560_000;
    const INIT: u64 = B * X264_VBV_INIT_PERMILLE / 1000;
    const FRAME_NS: u64 = 40_000_000; // 25 fps
    const PER_FRAME: u64 = R / 25; // 160 kbit
    const SLACK: f64 = 64.0; // tests/quality/thresholds.toml hrd_slack_bits

    fn bucket() -> CbrBucket {
        CbrBucket::new(R, B, INIT, FRAME_NS)
    }

    /// One picture through the probe logic; `filler` is the droppable x264 filler run in `size`.
    fn step(b: &mut CbrBucket, ts: u64, size: usize, filler: usize) -> (usize, usize) {
        b.arrive(Some(ts));
        let cut = b.shrink(size, filler);
        let add = b.remove(size - cut);
        (size - cut + add, add)
    }

    /// Independent check in the shape of the quality gate (tests/quality/qg/video.py `hrd_simulate`):
    /// arrival at R from t = 0, removal at init/R + (dts - dts0). Returns (underflows, overflows, max fill).
    fn gate(sizes: &[usize], frame_ns: u64, init_bits: f64) -> (usize, usize, f64) {
        let r = R as f64;
        let d0 = init_bits / r;
        let (mut cum, mut prev, mut under, mut over, mut max) = (0.0, 0.0, 0, 0, 0.0f64);
        for (i, s) in sizes.iter().enumerate() {
            let tr = d0 + (i as u64 * frame_ns) as f64 / 1e9;
            cum += *s as f64 * 8.0;
            if cum > r * tr + SLACK {
                under += 1;
            }
            let fullness = r * tr - prev;
            max = max.max(fullness);
            if fullness > B as f64 + SLACK && i + 1 < sizes.len() {
                over += 1;
            }
            prev = cum;
        }
        (under, over, max)
    }

    /// Deterministic pseudo-random sizes (LCG), no dependency.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self, lo: u64, hi: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            lo + (self.0 >> 33) % (hi - lo + 1)
        }
    }

    #[test]
    fn idr_then_small_p_frames_is_not_padded_until_the_bucket_is_full() {
        let mut b = bucket();
        // IDR of 300 kbit, then P pictures of 40 kbit: the bucket refills by 120 kbit per picture.
        let mut sizes = vec![];
        let (s, add) = step(&mut b, 0, 300_000 / 8, 0);
        assert_eq!(add, 0, "IDR padded");
        sizes.push(s);
        let mut first_pad = None;
        for n in 1..20u64 {
            b.arrive(Some(n * FRAME_NS));
            let before = b.before_bits();
            let add = b.remove(40_000 / 8);
            sizes.push(40_000 / 8 + add);
            let would_be = before - 40_000.0 + PER_FRAME as f64;
            if add == 0 {
                assert!(would_be <= B as f64, "frame {n}: overflow left unpadded");
            } else {
                first_pad.get_or_insert(n);
                assert!(
                    would_be > B as f64 - 100.0,
                    "frame {n}: padded {add} B before the bucket was full"
                );
            }
        }
        // After removal 504 - 300 = 204, then 324, then 444 kbit; 444 + 160 = 604 > 560: frame 2 is the first padded.
        assert_eq!(first_pad, Some(2));
        let (under, over, max) = gate(&sizes, FRAME_NS, INIT as f64);
        assert_eq!((under, over), (0, 0));
        assert!(
            max <= B as f64 && max > B as f64 - 200.0,
            "max fullness {max}"
        );
    }

    /// The pattern of the red ci-heavy run: IDR every 50 pictures larger than one frame budget. The old
    /// probe (target anchored on the first picture) left the CPB at its start level; the bucket must refill.
    #[test]
    fn periodic_large_idrs_never_underflow_or_overflow() {
        let mut b = bucket();
        let mut rng = Lcg(29);
        let mut sizes = vec![];
        for n in 0..5_000u64 {
            let s = if n % 50 == 0 {
                rng.next(280_000, 400_000)
            } else {
                rng.next(20_000, 150_000)
            };
            sizes.push(step(&mut b, n * FRAME_NS, (s / 8) as usize, 0).0);
        }
        let (under, over, max) = gate(&sizes, FRAME_NS, INIT as f64);
        assert_eq!((under, over), (0, 0), "max fullness {max}");
    }

    #[test]
    fn long_run_rate_is_exact_and_bucket_stays_within_cpb() {
        let mut b = bucket();
        let mut rng = Lcg(7);
        let mut cum = 0u64;
        let n_frames = 90_000u64; // one hour at 25 fps
        for n in 0..n_frames {
            let s = if n % 50 == 0 {
                rng.next(200_000, 350_000)
            } else {
                rng.next(1_000, 120_000)
            } / 8;
            b.arrive(Some(n * FRAME_NS));
            let before = b.before_bits();
            assert!(before <= B as f64, "frame {n}: {before} bits > B");
            let add = b.remove(s as usize);
            cum += (s + add as u64) * 8;
            // Delivered = R * t - fullness, fullness within [0, B].
            let delivered = R as f64 * (n * FRAME_NS) as f64 / 1e9 + INIT as f64;
            let after = delivered - cum as f64;
            assert!(
                after >= -SLACK && after <= B as f64,
                "frame {n}: fullness after removal {after}"
            );
        }
        let secs = (n_frames * FRAME_NS) as f64 / 1e9;
        let rate = cum as f64 / secs;
        assert!((rate - R as f64).abs() / (R as f64) < 1e-5, "rate {rate}");
    }

    /// Mini x264 model: its own bucket counts only its own bytes and emits filler when full. The stream
    /// carries extra bytes x264 does not count (SPS/PPS before every IDR, a few bytes per picture). Without the
    /// shrink correction the real bucket drifts down and underflows; with it, it stays clean.
    fn x264_like(correct: bool) -> (usize, usize, f64) {
        let mut b = bucket();
        let mut rng = Lcg(42);
        let (r, cap) = (R as i64, B as i64);
        let mut enc = INIT as i64; // x264 bucket before removal, bits
        let mut sizes = vec![];
        for n in 0..90_000u64 {
            // x264 keeps its own bucket >= 0 (it shrinks pictures when low).
            let want = if n % 50 == 0 {
                rng.next(250_000, 330_000)
            } else {
                rng.next(5_000, 60_000)
            } as i64;
            let pic = want.min(enc - 8_000).max(800) / 8 * 8;
            let mut after = enc - pic;
            let mut filler = 0i64;
            if after + r / 25 > cap {
                filler = ((after + r / 25 - cap + 7) / 8).max(FILLER_MIN as i64);
                after -= filler * 8;
            }
            enc = after + r / 25;
            let extra = if n % 50 == 0 { 40 } else { 2 };
            let size = (pic / 8 + filler + extra) as usize;
            let run = (filler as usize).saturating_sub(FILLER_MIN);
            b.arrive(Some(n * FRAME_NS));
            let cut = if correct { b.shrink(size, run) } else { 0 };
            let add = b.remove(size - cut);
            sizes.push(size - cut + add);
        }
        gate(&sizes, FRAME_NS, INIT as f64)
    }

    #[test]
    fn bytes_x264_does_not_count_are_taken_from_its_filler() {
        let (under, over, _) = x264_like(true);
        assert_eq!((under, over), (0, 0));
        let (under, _, _) = x264_like(false);
        assert!(
            under > 0,
            "the drift scenario should underflow without the correction"
        );
    }

    #[test]
    fn shrink_needs_x264_filler_and_never_lifts_above_target() {
        let mut b = bucket();
        b.arrive(Some(0));
        assert_eq!(b.shrink(10_000, 0), 0);
        // 504 kbit - 50 kbit + 160 kbit = 614 kbit > B: nothing to drop.
        assert_eq!(b.shrink(50_000 / 8, 1000), 0);
        // 504 - 400 + 160 = 264 kbit: 296 kbit short, capped at the 1000 filler bytes available.
        assert_eq!(b.shrink(400_000 / 8, 1000), 1000);
        // 504 - 120 + 160 = 544 kbit: ~16 kbit (minus the margin) short = ~1993 bytes.
        let cut = b.shrink(120_000 / 8, 100_000);
        let at_next = 504_000.0 - (120_000.0 - cut as f64 * 8.0) + 160_000.0;
        assert!(
            at_next <= B as f64 && at_next > B as f64 - 70.0,
            "{cut} -> {at_next}"
        );
    }

    #[test]
    fn timeline_restart_and_jump_reset_the_model() {
        let mut b = bucket();
        assert!(b.arrive(Some(5 * FRAME_NS)));
        b.remove(400_000 / 8);
        assert!(!b.arrive(Some(6 * FRAME_NS)));
        assert_eq!(b.before_bits(), 504_000.0 - 400_000.0 + 160_000.0);
        b.remove(1_000);
        assert!(b.arrive(Some(0)), "backwards");
        assert_eq!(b.before_bits(), INIT as f64);
        b.remove(1_000);
        assert!(b.arrive(Some(10 * MAX_STEP_NS)), "jump");
        b.remove(1_000);
        // Missing timestamp: one nominal interval.
        assert!(!b.arrive(None));
        b.remove(1_000);
        assert!(!b.arrive(Some(10 * MAX_STEP_NS + 2 * FRAME_NS)));
    }

    #[test]
    fn degenerate_buffer_never_pads_into_underflow() {
        // 40 ms buffer at 25 fps: B equals one frame budget, the target cannot be met. Do not pad below 0.
        let mut b = CbrBucket::new(R, PER_FRAME, PER_FRAME * 9 / 10, FRAME_NS);
        for n in 0..100u64 {
            b.arrive(Some(n * FRAME_NS));
            assert!(b.before_bits() >= 0.0);
            b.remove(500);
        }
    }

    #[test]
    fn filler_nal_layout_and_run() {
        let v = filler_nal(10);
        assert_eq!(v, [0, 0, 0, 1, 0x0C, 0xFF, 0xFF, 0xFF, 0xFF, 0x80]);
        assert_eq!(filler_nal(1).len(), FILLER_MIN);
        let mut au = vec![0, 0, 0, 1, 0x09, 0xF0, 0, 0, 1, 0x65, 1, 2, 3];
        assert_eq!(filler_run(&au), None);
        let off = au.len();
        au.extend_from_slice(&v);
        assert_eq!(filler_run(&au), Some((off + 5, 4)));
        assert_eq!(filler_run(&filler_nal(6)), None);
    }
}
