#!/usr/bin/env python3
"""Helper for the loudness scenarios of scripts/e2e-m1.sh (ADR 0002; stdlib only, run with `python3 -I`).

  loudness_e2e.py media DIR [--secs 20]       clips at clearly different levels (LEVELS below, 440 Hz sine), split into
                                              2 s TS segments for the mock TAMS gateway (DIR/flowN), plus DIR/reference.wav:
                                              the source audio of the whole playlist, decoded and concatenated in order
  loudness_e2e.py plan DIR OUT [--secs 20]    OUT/{mock.json,playlist.json,scenario.env} (free ports, origin, duration)
  loudness_e2e.py expect REPORT.json ID=STATUS ...
                                              the gate's JSON report must carry each check id with the given status
                                              (so a SKIPPED or missing check is never taken for a pass)

The playlist is deliberately not at -23 LUFS overall: a nominal -23 LUFS opener (so the first seconds, before the
scenario's PUT /api/loudness lands, do not matter) followed by alternating loud and quiet items. Without
normalization the programme integrates to about -20 LUFS, so `audio.loudness` only passes when the normalizer works,
and `audio.loudness_transparent` only passes when it is really off.
"""
import json
import math
import os
import socket
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "tests", "mock_tams"))

NS = 1_000_000_000
FREQ = 440
# 0.0771 sine amplitude on both channels = -23 LUFS integrated (scripts/gen-test-clip.sh calibration).
REF_AMPLITUDE = 0.0771
# Item levels in LUFS: opener at target, then +6 / -6 LU around it (inside the controller's +-12 dB gain range).
LEVELS = [-23.0, -17.0, -29.0, -17.0, -29.0]
EPOCH0 = 1000  # flow N starts at EPOCH0 + 4000 * N seconds on the TAI timeline
FLOW_IDS = [f"{k:08x}-1d00-4000-8000-{k:012x}" for k in range(1, len(LEVELS) + 1)]  # valid v4-shaped UUIDs


def amplitude(lufs):
    return REF_AMPLITUDE * 10 ** ((lufs + 23.0) / 20.0)


def free_port(kind=socket.SOCK_STREAM):
    s = socket.socket(socket.AF_INET, kind)
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def fmt_ts(ns):
    return f"{ns // NS}:{ns % NS}"


def cmd_media(d, secs):
    import segmenter
    os.makedirs(d, exist_ok=True)
    clips = []
    for k, lufs in enumerate(LEVELS, 1):
        clip = os.path.join(d, f"clip{k}.mp4")
        fd = os.path.join(d, f"flow{k}")
        if not os.path.exists(clip):
            env = dict(os.environ, VOLUME=f"{amplitude(lufs):.6f}", PATTERN="smpte", LABEL=f"ITEM {k}  {lufs:g} LUFS")
            subprocess.run([os.path.join(ROOT, "scripts", "gen-test-clip.sh"), clip, str(secs), str(FREQ)], check=True,
                           env=env, stdout=subprocess.DEVNULL)
        if not os.path.exists(os.path.join(fd, "manifest.json")):
            segmenter.split_clip(clip, fd, 2.0, EPOCH0 + 4000 * k)
        clips.append(clip)
        print(f"media ready: {fd} ({lufs:g} LUFS, amplitude {amplitude(lufs):.4f})")
    ref = os.path.join(d, "reference.wav")
    if not os.path.exists(ref):
        lst = os.path.join(d, "reference.txt")
        with open(lst, "w") as fh:
            for c in clips:
                fh.write(f"file '{c}'\n")
        subprocess.run(["ffmpeg", "-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-f", "concat", "-safe", "0",
                        "-i", lst, "-vn", "-c:a", "pcm_s24le", ref], check=True)
    print("reference:", ref)
    return 0


def cmd_plan(d, out, secs):
    os.makedirs(out, exist_ok=True)
    port = free_port()
    origin = f"http://127.0.0.1:{port}"
    cfg = {"host": "127.0.0.1", "port": port, "default_limit": 10,
           "auth": {"mode": "none", "api_token": "", "pat": "", "service_id": "tams", "sat_ttl_s": 3600},
           "presign": {"ttl_s": 300},
           "flows": [{"id": FLOW_IDS[k - 1], "label": f"loudness item {k}", "segments_dir": os.path.join(d, f"flow{k}"),
                      "epoch_s": EPOCH0 + 4000 * k} for k in range(1, len(LEVELS) + 1)],
           "faults": {}}
    with open(os.path.join(out, "mock.json"), "w") as fh:
        json.dump(cfg, fh, indent=1)
    items = []
    for k, lufs in enumerate(LEVELS, 1):
        e = (EPOCH0 + 4000 * k) * NS
        items.append({"id": f"item-{k}", "title": f"{lufs:g} LUFS", "tams": {
            "store": origin, "flow_id": FLOW_IDS[k - 1], "audio_flows": [], "timerange": f"[{fmt_ts(e)}_{fmt_ts(e + secs * NS)})"}})
    with open(os.path.join(out, "playlist.json"), "w") as fh:
        json.dump({"id": "e2e-loudness", "revision": 1, "name": "loudness levels", "loop": False, "items": items}, fh, indent=1)
    env = {"ORIGIN": origin, "HTTP_PORT": free_port(), "EXPECT_SECS": secs * len(LEVELS), "ITEM_SECS": secs,
           "RAW_INTEGRATED_LUFS": f"{raw_integrated():.1f}"}
    with open(os.path.join(out, "scenario.env"), "w") as fh:
        for k, v in env.items():
            fh.write(f"{k}={json.dumps(str(v))}\n")
    return 0


def raw_integrated():
    """Integrated loudness of the playlist as authored (equal-length steady items; relative gate -10 LU)."""
    ungated = 10 * math.log10(sum(10 ** (x / 10) for x in LEVELS) / len(LEVELS))
    kept = [x for x in LEVELS if x > ungated - 10]
    return 10 * math.log10(sum(10 ** (x / 10) for x in kept) / len(kept))


def cmd_expect(report, pairs):
    with open(report) as fh:
        res = {r["id"]: r for r in json.load(fh).get("results", [])}
    bad = 0
    for p in pairs:
        cid, _, want = p.partition("=")
        r = res.get(cid)
        got = r["status"] if r else "MISSING"
        ok = got == want
        bad += not ok
        print(f"  [{'ok' if ok else 'FAIL'}] {cid}: expected {want}, got {got}" + (f" ({r.get('detail', '')})" if r else ""))
    return 1 if bad else 0


def main(argv):
    if len(argv) < 2:
        print(__doc__)
        return 2
    secs = int(argv[argv.index("--secs") + 1]) if "--secs" in argv else 20
    if secs % 2:
        print("--secs must be a multiple of the 2 s segment length", file=sys.stderr)
        return 2
    if argv[0] == "media":
        return cmd_media(argv[1], secs)
    if argv[0] == "plan" and len(argv) >= 3:
        return cmd_plan(argv[1], argv[2], secs)
    if argv[0] == "expect" and len(argv) >= 3:
        return cmd_expect(argv[1], argv[2:])
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
