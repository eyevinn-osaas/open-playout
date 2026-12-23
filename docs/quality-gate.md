# Broadcast-distribution quality gate

An analyzer suite that checks the Open Playout output (MPEG-TS over SRT, H.264 + AAC) against
distribution standards. It runs locally and in CI, writes machine-readable JSON plus human reports
and exits non-zero on failure.

| Layer | Standard | Engine |
|---|---|---|
| Transport stream | ETSI TR 101 290 priority 1, 2, 3 | own parser (deterministic, PCR timeline) + TSDuck cross-check |
| Video | ITU-T H.264 Annex A/C/E, ETSI TS 101 154, ITU-R BT.709 | own SPS/VUI/SEI/slice parser, cross-checked with ffprobe + `ffmpeg -bsf trace_headers` |
| Audio | EBU R128 / ITU-R BS.1770-4, EBU Tech 3341/3342, EBU R37, AAC-LC | ffmpeg `ebur128`, own ADTS parser |
| SCTE-35 | ANSI/SCTE 35 (prepared for M2) | own splice_info_section parser, independently verified against TSDuck |

## Run it

```bash
# 1. on any captured TS
python3 -I tests/quality/quality_gate.py capture.ts \
    --json out.json --text out.txt --markdown out.md \
    [--reference source_clip.mp4] [--strict] [--config my.toml] [--set audio.target_lufs=-24] \
    [--only ts,video,audio,scte35] [--waivers tests/quality/waivers.toml]

# 2. end to end: server -> SRT -> capture -> gate (clip is generated at -23 LUFS)
scripts/e2e-m1.sh quality               # reports in target/e2e/quality.{json,txt,md}

# 3. loudness normalization (ADR 0002) on the real SRT output; `run` mode with the mock TAMS gateway
scripts/e2e-m1.sh loudness              # = loudness-on loudness-off loudness-toggle; reports in target/e2e/loudness-*/

# 4. the gate's own self-test: golden stream passes, 40+ broken streams fail for the right reason
scripts/e2e-m1.sh quality-selftest      # or: python3 -I tests/quality/selftest.py
```

Needs: Python >= 3.11 (stdlib only), ffmpeg + ffprobe. TSDuck (`brew install tsduck`, Ubuntu `.deb` from
the TSDuck GitHub releases) is strongly recommended. The end-to-end scenario also needs GStreamer and
`srt-live-transmit` like the other `e2e-m1.sh` scenarios.

Exit status: `0` gate passed (verdict `PASS` or `PASS_DEGRADED`), `1` at least one `FAIL` (or a `SKIPPED`
with `--strict` / `QG_STRICT=1`), `2` unreadable input.

Statuses: `PASS`, `FAIL`, `WARN` (advisory, does not fail), `INFO`, `N/A` (not applicable, with the reason, e.g.
no SCTE-35 yet), `SKIPPED` (a tool is missing), `WAIVED` (a known finding, see below).

## Degraded mode (never a silent pass)

If TSDuck is missing every `tsd.*` check is reported as
`SKIPPED: tsduck missing ...`, the verdict becomes `PASS_DEGRADED`, and the own-parser results plus the
checks of `tests/e2e/analyze_ts.py` (section "Baseline") still run. With `--strict` (CI sets `QG_STRICT=1`)
the skipped checks fail the gate. Missing ffmpeg/ffprobe likewise yields `SKIPPED` lines for the loudness
and cross-check items. `QG_NO_TSDUCK=1` forces this path (used by the self-test).

## Thresholds

All thresholds are in `tests/quality/thresholds.toml`; every value has a comment naming the standard or the
engineering reason. Override per use with `--config other.toml` (only the keys you change) or
`--set section.key=value`. Key decisions:

* PCR repetition 40 ms (TR 101 290 2.3a), PCR accuracy +-500 ns (2.4), PAT/PMT 500 ms (1.3a/1.5a), PTS 700 ms (2.5).
* H.264 High/Main, level <= 4.0 (TS 101 154), BT.709 limited-range VUI, 25 fps timing info, GOP = 2 s
  (`gop_seconds`), no B-frames (server policy), CBR HRD with 4000 kbit/s and 4000 kbit CPB (server defaults).
* Loudness -23 LUFS +-1 LU (R128 live tolerance), true peak <= -1 dBTP, LRA advisory only (Tech 3342),
  A/V offset: audio at most 40 ms early / 60 ms late (R37), drift <= 10 ppm (engineering budget).
* SCTE-35: pre-roll >= 4 s (SCTE 67 operational practice; adjust to your ad-insertion contract).

## Check catalogue (`id`, TR 101 290 name)

TS layer, own parser (`tr.*`): `sync_byte` 1.2, `sync_loss` 1.1, `pat_error` 1.3.a, `pmt_error` 1.5.a, `cc` 1.4,
`pid_error` 1.6, `tei` 2.1, `crc` 2.2, `pcr_repetition` 2.3a, `pcr_discontinuity` 2.3b, `pcr_accuracy` 2.4,
`pts_repetition.<pid>` 2.5, `cat` 2.6, `unreferenced_pid` 3.4, `stc_dts` + `decode_delay` (T-STD EB under/overflow
proxy for 3.3 Buffer_error), `si.*` 3.1/3.5/3.6/3.8 (`N/A` for a bare PAT/PMT SRT stream unless
`ts.require_dvb_si=true`), `mux_bitrate`.
TSDuck (`tsd.*`): `analyze` (tsanalyze counters), `continuity` (`tsp -P continuity`), `psi_repetition`,
`pcr_accuracy` (`tsp -P pcrverify`), `error_analysis`, `sections` (tstables vs own CRC/section parse).
Video (`video.*`): `profile`, `level`, `format`, `level_limits` (Table A-1: MaxFS/MaxMBPS/DPB/MaxBR/MaxCPB),
`vui_present/colour/range/timing/sar`, `crosscheck` (own SPS parser vs ffprobe/trace_headers), `cadence`,
`no_bframes`, `closed_gop`, `starts_with_idr`, `gop`, `max_idr_interval`, `param_sets_at_idr`, `aud`, `bitrate`,
`hrd_present`, `hrd_params`, `vbv_underflow`, `cbr_overflow` (Annex C.1.2 simulation using the buffering-period
SEI), `slices` (info).
Audio (`audio.*`): `params` (AAC profile/rate/channels), `bitrate`, `cadence`, `av_initial_offset`, `av_drift`,
`loudness`, `true_peak`, `lra`, `loudness_transparent` (needs `--reference`: output level equals source level),
`silence` (advisory).

`audio.loudness_transparent` is only expected to pass with loudness normalization **off** (ADR 0002 §4: off means
`volume` 1.0 and the limiter bypassed). With normalization on, the server deliberately changes the programme level, so
a source that is not already at the target fails the transparency check by design; check `audio.loudness` and
`audio.true_peak` instead. Conversely, `audio.loudness` against -23 LUFS only makes sense for an off-target source when
normalization is on (or when the source is already at -23 LUFS).
SCTE-35 (`scte35.*`): `present` (reports NOT PRESENT as `N/A`; `scte35.require=true` makes it a FAIL),
`registration`, `crc`, `structure`, `splice_time` (pts_time + pts_adjustment lands in the stream), `preroll`,
`idr_at_splice` (an IDR access unit with in-band SPS/PPS sits at the splice PTS).

The JSON report (`schema: open-playout-quality-gate/1`) has `verdict`, `counts`, `meta` (measured values such as
PCR interval, loudness, drift) and `results[]` with `id`, `status`, `tr101290`, `standard`, `measured`,
`threshold`, `detail`, `engine`.

## Waivers (known findings)

`tests/quality/waivers.toml` (empty by default) maps a check id to a reason. A waived FAIL/WARN is shown as
`WAIVED` with the reason, never as PASS, and does not fail the gate. Use `--waivers` while a finding is open.

## Self-test and streams used

`tests/quality/selftest.py` builds a golden stream with ffmpeg/libx264 (`tools/make_streams.py`) and checks that
the gate passes it, then applies damage with `tools/synth.py` (sync byte, TEI, CC, PAT/PMT gap, bad PMT CRC,
missing PCR, PCR jump, PCR jitter, vanished audio PID, unreferenced PID, truncation, A/V drift) or re-encodes
variants (no colour VUI, full range, B-frames, baseline profile, level 5.1, GOP 100, 29.97 fps, no HRD, rate
mismatch, wrong resolution, CBR without filler, loud/quiet/clipping audio, 44.1 kHz, mono, 150 ms A/V offset,
silence) and injects synthetic SCTE-35 (splice_insert, time_signal, pts_adjustment, bad CRC, non-IDR splice,
short pre-roll, splice outside the stream). Each broken stream must fail the expected check ids. The SCTE-35
section builder is byte-identical to TSDuck's `tstabcomp` output and TSDuck decodes the generated stream
(`tstables --pid 496`), so the parser and the generator are independently verified.

## CI

`.github/workflows/ci.yml`: job `rust` runs `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets
-- -D warnings`, `cargo test --workspace`. `.github/workflows/ci-heavy.yml`: job `quality-gate` installs GStreamer, SRT
tools, ffmpeg and the official TSDuck `.deb`, runs the self-test and `scripts/e2e-m1.sh all quality` with `QG_STRICT=1`
(`all` expands in place to `basic loop rejects-format rejects-broken`, so `quality` runs after them; before #30 the
`all` expansion dropped `quality`), outside pull requests also `scripts/e2e-m1.sh loudness`, and uploads `quality.{json,txt,md}` (also in the job summary). The workflow was authored without a runner, so package names
may need a tweak on first run.

## Loudness end-to-end (`scripts/e2e-m1.sh loudness`)

The playlist is five 20 s items at -23 / -17 / -29 / -17 / -29 LUFS (440 Hz tone, `E2E_LOUDNESS_ITEM_SECS` changes the
length), served by `tests/mock_tams` and played with `playout-server run`; the helper is
`tests/quality/tools/loudness_e2e.py`. As authored it integrates to about -20 LUFS, so the absolute check only passes
when the normalizer works.

| Scenario | Control | Must pass |
|---|---|---|
| `loudness-on` | `PUT /api/loudness {"enabled":true,"preset":"r128"}` during the -23 LUFS opener | whole gate; `audio.loudness` -23 LUFS +-1 LU and `audio.true_peak` <= -1 dBTP (ffmpeg `ebur128=peak=true`) are PASS |
| `loudness-off` | `PUT /api/loudness {"enabled":false,...}` | whole gate with `--reference` = the source audio of the playlist; `audio.loudness_transparent` PASS (+-0.5 LU); `audio.loudness` is `WAIVED` (the source is off target on purpose) |
| `loudness-toggle` | `PUT /api/loudness` flipped on/off every 10 s for the whole run | whole gate (`audio.loudness` `WAIVED`); TR 101 290 `tr.cc`, `tr.pcr_discontinuity`, `tr.pcr_repetition`, `tr.pcr_accuracy`, `tr.sync_loss`, `tsd.continuity` and `audio.cadence` / `video.cadence` PASS: no TS discontinuity from a live switch |

Each scenario also asserts the listed check ids by name in `quality.json` (a SKIPPED or missing check is a failure, not a
pass), runs `tests/e2e/analyze_ts.py` on the capture, requires every `PUT` to return 200 with the requested `enabled`, and
requires a clean server exit at the end of the playlist without a panic. It runs in `ci-heavy.yml` on `main`, nightly, on
tags and on demand, not as a PR check. The tones are steady sines (crest factor 3 dB), so the true-peak limit is
checked, but the limiter is not driven into gain reduction. Not exercised: a broadcaster's downstream loudness check.
All three scenarios waive `video.vbv_underflow` (shown as `WAIVED`, never PASS): a pre-existing video encoder finding,
not in scope of the loudness e2e (#17) and tracked in #29. The `quality` scenario waives the same check, and only that
one, for the same reason (#29), via a generated `target/e2e/quality.waivers.toml`; every other finding fails it. Remove
both waivers when #29 is fixed.

## Known limits

* The capture carries no arrival timestamps, so timing is on the PCR timeline. PCR accuracy is measured against
  the constant-bitrate byte-position model (the server muxes CBR with null packets, ADR 0001); a VBR mux needs
  `ts.assume_cbr=false`, which turns that check into `N/A`.
* Buffer_error (TR 101 290 3.3) is covered by an EB underflow/overflow proxy plus the H.264 CPB simulation, not a
  full TB/MB/EB T-STD model. 3.7 Empty_buffer/Data_delay are `N/A`.
* VMAF/PSNR is out of scope. Loudness needs >= 5 s of audio, A/V drift >= 8 s.
* The Python parser reads the file into memory (about 20 MB/s). For hour-long soak captures cut the capture into
  10-minute windows (`ffmpeg -c copy -f segment -segment_time 600`) and gate each window.
* Not testable in CI: WHEP/WebRTC playback and TURN, SRT behaviour over a real network path, TAMS.
