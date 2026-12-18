#!/usr/bin/env python3
"""Self-test of the quality gate: it must PASS a known-good stream and FAIL each deliberately broken one
for the right reason. Builds all streams with ffmpeg (+ own TS mutators); needs no server and no GStreamer.

Usage: selftest.py [--out DIR] [--only substring] [--keep]
Exit status 0 when every case behaves as expected.
"""
import argparse
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from tools import make_streams as ms, synth  # noqa: E402
from qg import tsduck  # noqa: E402

GATE = os.path.join(HERE, "quality_gate.py")
NOHRD = "aud=1:force-cfr=1:colorprim=bt709:transfer=bt709:colormatrix=bt709:range=tv:nal-hrd=none"


def run_gate(ts_path, out, extra=(), env=None):
    jp = ts_path + ".json"
    # The cases pick --strict themselves; do not inherit CI's QG_STRICT=1 (it would fail the degraded case).
    e = dict(os.environ, QG_STRICT="0", **(env or {}))
    r = subprocess.run([sys.executable, "-I", GATE, ts_path, "--json", jp, "--text", ts_path + ".txt", "--quiet", *extra], capture_output=True, text=True, env=e)
    if r.returncode not in (0, 1):
        raise RuntimeError(f"gate crashed (rc={r.returncode}): {r.stderr[-800:]}")
    j = json.load(open(jp))
    status = {x["id"]: x["status"] for x in j["results"]}
    return r.returncode, j, status


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(os.path.dirname(os.path.dirname(HERE)), "target", "quality-selftest"))
    ap.add_argument("--only", default="")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    P = lambda n: os.path.join(a.out, n + ".ts")  # noqa: E731
    t0 = time.time()
    results = []

    def case(name, expect_fail, path, extra=(), expect_pass=False, expect_status=None, env=None):
        if a.only and a.only not in name:
            return
        rc, j, st = run_gate(path, a.out, extra, env)
        failing = {k for k, v in st.items() if v == "FAIL"}
        problems = []
        if expect_pass:
            if rc != 0 or failing:
                problems.append(f"expected PASS but failed: {sorted(failing)}")
        else:
            missing = [x for x in expect_fail if st.get(x) != "FAIL"]
            if missing:
                problems.append(f"expected FAIL not raised: {missing} (got {[st.get(x) for x in missing]})")
            if rc != 1:
                problems.append(f"exit code {rc}, expected 1")
        for k, v in (expect_status or {}).items():
            if st.get(k) != v:
                problems.append(f"{k} is {st.get(k)}, expected {v}")
        results.append((name, problems, sorted(failing)))
        print(f"[{'ok  ' if not problems else 'FAIL'}] {name:34} failing checks: {', '.join(sorted(failing)) or '-'}" + ("" if not problems else "\n         " + "; ".join(problems)), flush=True)

    # ---- positive
    good = ms.build(P("golden"))
    case("golden (must pass)", [], good, expect_pass=True, expect_status={"scte35.present": "N/A"})
    case("golden --reference transparency", [], good, extra=["--reference", good], expect_pass=True, expect_status={"audio.loudness_transparent": "PASS"})

    # ---- degraded: tsduck missing -> SKIPPED lines, no silent pass; --strict fails
    rc, j, st = run_gate(good, a.out, env={"QG_NO_TSDUCK": "1"})
    sk = [k for k, v in st.items() if v == "SKIPPED"]
    pr = []
    if not any(k.startswith("tsd.") for k in sk):
        pr.append("no SKIPPED tsduck checks reported")
    if j["verdict"] != "PASS_DEGRADED" or rc != 0:
        pr.append(f"verdict {j['verdict']} rc {rc}, expected PASS_DEGRADED/0")
    if not any("SKIPPED: tsduck missing" in x["detail"] for x in j["results"]):
        pr.append("missing 'SKIPPED: tsduck missing' text")
    rc2, j2, _ = run_gate(good, a.out, extra=["--strict"], env={"QG_NO_TSDUCK": "1"})
    if rc2 != 1:
        pr.append("--strict did not fail on SKIPPED")
    results.append(("degraded without tsduck", pr, []))
    print(f"[{'ok  ' if not pr else 'FAIL'}] degraded without tsduck (SKIPPED lines, --strict fails) {'; '.join(pr)}", flush=True)

    # ---- TS layer: mutate the golden stream
    def mut(name, op, expect, **kw):
        if a.only and a.only not in name:
            return
        dst = P(name)
        synth.mutate(good, dst, op, **kw)
        case(name, expect, dst)

    mut("ts_sync_byte", "sync", ["tr.sync_byte", "tr.sync_loss"], at=3.0)
    mut("ts_tei", "tei", ["tr.tei"], at=3.0)
    mut("ts_cc_drop", "drop_pid", ["tr.cc", "tsd.continuity"] if tsduck.available() else ["tr.cc"], pid=0x100, start=3.0, end=3.1)
    mut("ts_psi_gap", "drop_psi", ["tr.pat_error", "tr.pmt_error"], start=4.0, end=5.0)
    mut("ts_crc_pmt", "crc_pmt", ["tr.crc"])
    mut("ts_pcr_missing", "strip_pcr", ["tr.pcr_repetition"], start=5.0, end=5.3)
    mut("ts_pcr_jump", "pcr_jump", ["tr.pcr_discontinuity"], at=6.0, seconds=1.0)
    mut("ts_pcr_jitter", "pcr_jitter", ["tr.pcr_accuracy"] + (["tsd.pcr_accuracy"] if tsduck.available() else []), ns=5000)
    mut("ts_audio_pid_gone", "drop_pid", ["tr.pid_error", "tr.pts_repetition.0x101"], pid=0x101, start=3.0, end=10.0, fix_cc=True)
    mut("ts_unreferenced_pid", "unreferenced", ["tr.unreferenced_pid"])
    mut("ts_truncated", "truncate", ["tr.sync_byte"])
    mut("av_drift_500ppm", "audio_drift", ["audio.av_drift"], ppm=500)

    # ---- video conformance variants
    def enc(name, expect, **kw):
        if a.only and a.only not in name:
            return
        case(name, expect, ms.build(P(name), **kw))

    enc("v_no_colour_vui", ["video.vui_colour"], x264_params="nal-hrd=cbr:force-cfr=1:aud=1", color_flags=False)
    enc("v_full_range", ["video.vui_range"], x264_params=ms.X264_DEFAULT.replace("range=tv", "range=pc"), color_flags=False, extra_video=["-color_range", "pc"])
    enc("v_bframes", ["video.no_bframes"], bframes=3, extra_video=["-x264-params", ms.X264_DEFAULT + ":bframes=3:b-adapt=0"])
    enc("v_baseline_profile", ["video.profile"], profile="baseline", x264_params=ms.X264_DEFAULT)
    enc("v_level_5_1", ["video.level"], level="5.1")
    enc("v_gop_100", ["video.gop"], gop=100)
    enc("v_fps_30000_1001", ["video.vui_timing"], fps="30000/1001")
    enc("v_no_hrd", ["video.hrd_present"], x264_params=NOHRD)
    enc("v_hrd_params_mismatch_8mbit", ["video.bitrate", "video.hrd_params"], bitrate="8000k", maxrate="8000k", bufsize="8000k", muxrate=9600000)
    enc("v_overrate_no_hrd", ["video.bitrate", "video.vbv_underflow"], bitrate="8000k", maxrate="8000k", bufsize="8000k", muxrate=9600000, x264_params=NOHRD)
    enc("v_720p_as_1080p", ["video.format"], size="1920x1080", level="4.0", muxrate=6000000)
    # HRD CBR overflow: HRD signalled but filler stripped from a trivial picture
    enc("v_cbr_without_filler", ["video.cbr_overflow"], secs=24, vf="scale=320:180,scale=1280:720", video_bsf="filter_units=remove_types=12")

    # ---- audio variants
    enc("a_too_loud", ["audio.loudness"], audio_filter="volume=+10dB")
    enc("a_clipping_true_peak", ["audio.true_peak"], audio_filter="volume=20.5dB")
    enc("a_too_quiet", ["audio.loudness"], audio_filter="volume=-12dB")
    enc("a_44k1", ["audio.params"], ar=44100)
    enc("a_mono", ["audio.params"], ac=1)
    enc("a_av_offset_150ms", ["audio.av_initial_offset"], a_offset=0.15)
    if not a.only or "a_silence" in a.only:
        pth = ms.build(P("a_silence"), secs=20, audio_filter="volume=-1.2dB,volume=enable='between(t,5,14)':volume=0")
        rc, j, st = run_gate(pth, a.out)
        ok = st.get("audio.silence") == "WARN"
        results.append(("a_silence (WARN)", [] if ok else [f"audio.silence={st.get('audio.silence')}"], []))
        print(f"[{'ok  ' if ok else 'FAIL'}] a_silence (WARN)                     audio.silence={st.get('audio.silence')}", flush=True)

    # ---- HRD slack: bounded, M3 only (unit level on hrd_simulate with synthetic access units)
    from qg import video as qv
    def sim(first_bits, slack):
        aus = [{"dts": 90000 * i * 40 // 1000, "bytes": (first_bits if i == 0 else 4000 * 40 // 8) // (8 if i == 0 else 1), "sei": []} for i in range(30)]
        return qv.hrd_simulate(aus, {}, 4_000_000, 560_000, True, slack)["underflow"]
    for nm, bits, slack, want_fail in [("hrd_within_cpb_ok", 500_000, 64, False), ("hrd_20pct_over_fails", 672_000, 64, True),
                                       ("hrd_slack_default_571k_fails", 572_000, 64, True)]:
        if a.only and a.only not in "hrd_slack":
            continue
        got = sim(bits, slack) > 0
        pr = [] if got == want_fail else [f"underflow detected={got}, expected {want_fail}"]
        results.append((nm, pr, []))
        print(f"[{'ok  ' if not pr else 'FAIL'}] {nm:34} underflow detected={got}" + ("" if not pr else "\n         " + "; ".join(pr)), flush=True)

    # ---- SCTE-35 (synthetic injection into the golden TS)
    ts, aus = synth.video_aus(good)
    idr = [i for i, x in enumerate(aus) if x["idr"]]
    p_idr, p_non = aus[idr[3]]["pts"], aus[idr[3] + 7]["pts"]
    def scte(name, sections, expect=(), ok=False, **kw):
        if a.only and a.only not in name:
            return
        dst = P(name)
        synth.inject_scte35(good, dst, sections, **kw)
        case(name, list(expect), dst, expect_pass=ok, expect_status={"scte35.present": "PASS"} if ok else None)
    scte("scte_ok_splice_insert", [(0.5, synth.splice_insert(7, p_idr, duration90k=2700000))], ok=True)
    scte("scte_ok_time_signal", [(0.5, synth.time_signal(p_idr, seg_event_id=3, duration90k=2700000))], ok=True)
    scte("scte_ok_pts_adjustment", [(0.5, synth.splice_insert(7, (p_idr - 90000 * 100) % (1 << 33), pts_adjustment=90000 * 100))], ok=True)
    scte("scte_ok_cancel", [(0.5, synth.splice_insert(7, p_idr, duration90k=2700000)), (1.0, synth.splice_cancel(7))], ok=True)
    scte("scte_cancel_unannounced", [(0.5, synth.splice_insert(7, p_idr, duration90k=2700000)), (1.0, synth.splice_cancel(99))], ["scte35.cancel"])
    scte("scte_cancel_after_splice", [(0.5, synth.splice_insert(7, p_idr, duration90k=2700000)), (idr[3] / 25 + 2.0, synth.splice_cancel(7))], ["scte35.cancel"])
    scte("scte_bad_crc", [(0.5, synth.splice_insert(9, p_idr, good_crc=False))], ["scte35.crc"])
    scte("scte_not_idr", [(0.5, synth.splice_insert(8, p_non))], ["scte35.idr_at_splice"])
    scte("scte_short_preroll", [(idr[3] / 25 - 1.5, synth.splice_insert(10, p_idr))], ["scte35.preroll"])
    scte("scte_pts_outside_stream", [(0.5, synth.splice_insert(11, p_idr + 90000 * 600))], ["scte35.splice_time"])
    scte("scte_no_registration", [(0.5, synth.splice_insert(12, p_idr))], expect=[], ok=True, registration=False)

    bad = [r for r in results if r[1]]
    print(f"\nself-test: {len(results) - len(bad)}/{len(results)} cases behaved as expected ({time.time() - t0:.0f}s), streams in {a.out}")
    if bad:
        print("FAILED cases: " + ", ".join(b[0] for b in bad))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
