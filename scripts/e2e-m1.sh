#!/usr/bin/env bash
# Milestone 1 end-to-end verification: local file -> MPEG-TS over SRT (caller) -> listener -> analysis.
#
# Usage: scripts/e2e-m1.sh [scenario ...]      (default: all)
# Scenarios:
#   basic          play a short clip once; TS valid, duration ~= clip, server exits 0 at EOF
#   loop           --loop for > 3 clip lengths; no CC/PCR/PTS discontinuity across loop boundaries
#   rejects-format a 640x360 clip must be rejected (ADR 0001 s11) with non-zero exit and a clear error
#   rejects-broken a truncated/corrupt clip must fail cleanly (non-zero, no panic, no hang)
#   all            = basic loop rejects-format rejects-broken (the default); expanded in place, so
#                  `all quality` runs those four and then `quality`
#   quality        (opt-in, not part of `all`) play a -23 LUFS clip once and run the broadcast quality gate
#                  (tests/quality/quality_gate.py: ETSI TR 101 290, H.264 conformance, EBU R128, A/V sync,
#                  SCTE-35) on the captured TS; reports in $OUT/quality.{json,txt,md}; non-zero on FAIL;
#                  video.vbv_underflow is waived (WAIVED, never PASS) via $OUT/quality.waivers.toml (#29)
#   quality-selftest  (opt-in) the gate's own self-test: a golden stream must pass and ~40 deliberately
#                  broken streams must fail for the right reason (needs ffmpeg; no server involved)
#   loudness-on    (opt-in) `run` mode, mock TAMS playlist of 5 items at -23/-17/-29/-17/-29 LUFS, PUT /api/loudness
#                  {enabled:true, preset:r128} at start: output integrated -23 LUFS +-1 LU, true peak <= -1 dBTP (ADR 0002)
#   loudness-off   (opt-in) same playlist, normalization off: audio.loudness_transparent passes against the source audio
#   loudness-toggle (opt-in) same playlist, PUT /api/loudness flipped on/off every 10 s: TR 101 290 (CC, PCR) and
#                  audio/video PTS cadence stay clean, no TS discontinuity
#   loudness       = loudness-on loudness-off loudness-toggle (needs ffmpeg and curl; run in ci-heavy on main only)
#
# Env:
#   PLAYOUT_BIN      server binary (default target/debug/playout-server; built with cargo if missing)
#   E2E_OUT          output dir (default target/e2e)
#   E2E_PORT         SRT listener port (default: random free UDP port in 20000-30000)
#   E2E_STREAMID     SRT streamid (default e2e-m1)
#   E2E_CLIP_SECS    clip length for basic (default 10); loop uses E2E_LOOP_CLIP_SECS (default 6)
#   E2E_SRT_PARAMS   extra query params appended to the srt URI (e.g. "&latency=200")
#   E2E_QG_ARGS      extra arguments for quality_gate.py (e.g. "--strict --waivers tests/quality/waivers.toml")
#                    (a --waivers here replaces the waivers file the quality/loudness scenarios generate)
#   E2E_QUALITY_SECS clip length for the quality scenario (default 24: >= 12 GOPs of 2 s for A/V drift stats)
#   E2E_SERVER_CMD   override server command (default "$PLAYOUT_BIN"); invoked as
#                    $E2E_SERVER_CMD play --file F --srt-uri URI [--loop]   (used to self-test the harness);
#                    the loudness scenarios invoke $E2E_SERVER_CMD run --playlist F --srt-uri URI with HTTP_PORT, TAMS_URL
#   E2E_LOUDNESS_ITEM_SECS  item length for the loudness scenarios (default 20, even: 2 s TAMS segments)
# Exit status: 0 all selected scenarios pass, 1 failure, 77 server binary unavailable (skipped).
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${E2E_OUT:-$ROOT/target/e2e}"
BIN="${PLAYOUT_BIN:-$ROOT/target/debug/playout-server}"
SERVER_CMD="${E2E_SERVER_CMD:-$BIN}"
STREAMID="${E2E_STREAMID:-e2e-m1}"
CLIP_SECS="${E2E_CLIP_SECS:-10}"
LOOP_CLIP_SECS="${E2E_LOOP_CLIP_SECS:-6}"
EXTRA="${E2E_SRT_PARAMS:-}"
ANALYZE=(python3 -I "$ROOT/tests/e2e/analyze_ts.py")
mkdir -p "$OUT"

for tool in srt-live-transmit gst-launch-1.0 ffprobe python3; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 2; }
done

if [[ -z "${E2E_SERVER_CMD:-}" && ! -x "$BIN" ]]; then
  echo "building playout-server..." >&2
  (cd "$ROOT" && cargo build -p playout-server) >&2 || { echo "SKIP: cannot build playout-server" >&2; exit 77; }
fi

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n "$p" ]] && kill "$p" 2>/dev/null; done; }
trap cleanup EXIT

free_port() {
  if [[ -n "${E2E_PORT:-}" ]]; then echo "$E2E_PORT"; return; fi
  local p
  for _ in $(seq 1 50); do
    p=$((20000 + RANDOM % 10000))
    lsof -nP -iUDP:"$p" >/dev/null 2>&1 || { echo "$p"; return; }
  done
  echo "no free port" >&2; return 1
}

# wait_pid PID TIMEOUT_SECS -> 0 if exited in time (sets WAIT_RC), 1 on timeout
wait_pid() {
  local pid=$1 t=$2 i=0
  while kill -0 "$pid" 2>/dev/null; do
    ((i++ >= t * 10)) && return 1
    sleep 0.1
  done
  wait "$pid" 2>/dev/null; WAIT_RC=$?
  return 0
}

gen_clip() { # path secs [WIDTH HEIGHT]
  [[ -s "$1" ]] && return 0
  WIDTH="${3:-1280}" HEIGHT="${4:-720}" "$ROOT/scripts/gen-test-clip.sh" "$1" "$2" >/dev/null || { echo "clip generation failed" >&2; return 1; }
}

# start_receiver PORT OUTFILE LOG  -> sets RECV_PID. Waits until the listener socket is bound.
start_receiver() {
  srt-live-transmit -a:no -to:120 -tm:1 -q "srt://:$1?mode=listener&latency=120" "file://con" >"$2" 2>"$3" &
  RECV_PID=$!; PIDS+=("$RECV_PID")
  for _ in $(seq 1 50); do
    lsof -nP -iUDP:"$1" >/dev/null 2>&1 && return 0
    kill -0 "$RECV_PID" 2>/dev/null || { echo "receiver died: $(cat "$3")" >&2; return 1; }
    sleep 0.1
  done
  echo "receiver did not bind UDP $1" >&2; return 1
}

# start_server CLIP URI LOGFILE [extra args...] -> sets SRV_PID
start_server() {
  local clip=$1 uri=$2 log=$3; shift 3
  # shellcheck disable=SC2086
  $SERVER_CMD play --file "$clip" --srt-uri "$uri" "$@" >"$log" 2>&1 &
  SRV_PID=$!; PIDS+=("$SRV_PID")
}

FAILS=()
fail() { echo "  SCENARIO FAIL: $*"; FAILS+=("$CUR: $*"); }

analyze() { # ts args... ; prints analyzer output to file and summary
  local ts=$1; shift
  "${ANALYZE[@]}" "$ts" "$@" >"$ts.report" 2>&1; local rc=$?
  if ((rc == 0)); then echo "  analyzer: PASS ($ts.report)"; else
    fail "analyzer rc=$rc"; sed 's/^/    /' "$ts.report" | grep -E "FAIL|RESULT|  - " | head -20
  fi
}

check_no_panic() {
  if grep -qiE "panicked at|RUST_BACKTRACE|stack backtrace" "$1"; then fail "server panicked (see $1)"; return 1; fi
}

scenario_basic() {
  local secs=$CLIP_SECS clip="$OUT/clip_${CLIP_SECS}s.mp4" port ts="$OUT/basic.ts"
  gen_clip "$clip" "$secs" || { fail "no clip"; return; }
  port=$(free_port) || { fail "no port"; return; }
  rm -f "$ts"
  start_receiver "$port" "$ts" "$OUT/basic.recv.log" || { fail "receiver"; return; }
  local rpid=$RECV_PID
  start_server "$clip" "srt://127.0.0.1:$port?streamid=$STREAMID$EXTRA" "$OUT/basic.server.log"
  local spid=$SRV_PID
  if ! wait_pid "$spid" $((secs * 3 + 30)); then fail "server did not exit after EOF within $((secs * 3 + 30))s"; kill "$spid" 2>/dev/null; else
    [[ $WAIT_RC -eq 0 ]] || fail "server exit code $WAIT_RC at EOF (expected 0)"
  fi
  wait_pid "$rpid" 15 || { echo "  (receiver still open 15s after server exit; stopping it)"; kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null; }
  check_no_panic "$OUT/basic.server.log"
  [[ -s "$ts" ]] || { fail "no data received"; return; }
  analyze "$ts" --expect-duration "$secs" --duration-tol 1.0
}

scenario_loop() {
  local secs=$LOOP_CLIP_SECS clip="$OUT/clip_${LOOP_CLIP_SECS}s.mp4" port ts="$OUT/loop.ts"
  local run=$((secs * 3 + 4))      # > 3 clip lengths => >= 3 loop boundaries
  gen_clip "$clip" "$secs" || { fail "no clip"; return; }
  port=$(free_port) || { fail "no port"; return; }
  rm -f "$ts"
  start_receiver "$port" "$ts" "$OUT/loop.recv.log" || { fail "receiver"; return; }
  local rpid=$RECV_PID
  start_server "$clip" "srt://127.0.0.1:$port?streamid=$STREAMID$EXTRA" "$OUT/loop.server.log" --loop
  local spid=$SRV_PID
  sleep "$run"
  if ! kill -0 "$spid" 2>/dev/null; then
    wait "$spid" 2>/dev/null; fail "server exited by itself (rc=$?) while looping; stream must never stop"
  else
    kill -TERM "$spid" 2>/dev/null
    wait_pid "$spid" 10 || { echo "  (server ignored SIGTERM for 10s; killing)"; kill -9 "$spid" 2>/dev/null; }
  fi
  wait_pid "$rpid" 15 || { kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null; }
  check_no_panic "$OUT/loop.server.log"
  [[ -s "$ts" ]] || { fail "no data received"; return; }
  # >= 2.5 clip lengths of media must have arrived, i.e. at least 2 loop boundaries crossed.
  analyze "$ts" --min-duration "$(python3 -c "print($secs*2.5)")"
}

scenario_quality() {
  local secs=${E2E_QUALITY_SECS:-24} clip="$OUT/clip_${E2E_QUALITY_SECS:-24}s_m23lufs.mp4" port ts="$OUT/quality.ts"
  # 0.0771 sine amplitude = -23 LUFS integrated (mono-equivalent on both channels), so the loudness check is meaningful
  [[ -s "$clip" ]] || VOLUME=0.0771 "$ROOT/scripts/gen-test-clip.sh" "$clip" "$secs" >/dev/null || { fail "no clip"; return; }
  port=$(free_port) || { fail "no port"; return; }
  rm -f "$ts"
  start_receiver "$port" "$ts" "$OUT/quality.recv.log" || { fail "receiver"; return; }
  local rpid=$RECV_PID
  start_server "$clip" "srt://127.0.0.1:$port?streamid=$STREAMID$EXTRA" "$OUT/quality.server.log"
  local spid=$SRV_PID
  wait_pid "$spid" $((secs * 3 + 30)) || { fail "server did not exit after EOF"; kill "$spid" 2>/dev/null; }
  wait_pid "$rpid" 15 || { kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null; }
  check_no_panic "$OUT/quality.server.log"
  [[ -s "$ts" ]] || { fail "no data received"; return; }
  # video.vbv_underflow is waived (shown as WAIVED, never PASS): a known video encoder finding tracked in #29.
  # Remove this line when #29 is fixed. Any other finding fails the gate.
  printf '[waivers]\n"video.vbv_underflow" = "e2e quality: known video encoder finding, tracked in #29"\n' >"$OUT/quality.waivers.toml"
  # shellcheck disable=SC2086
  python3 -I "$ROOT/tests/quality/quality_gate.py" "$ts" --reference "$clip" \
    --json "$OUT/quality.json" --text "$OUT/quality.txt" --markdown "$OUT/quality.md" --quiet \
    --waivers "$OUT/quality.waivers.toml" ${E2E_QG_ARGS:-}
  local rc=$?
  grep -E "^\[(FAIL|SKIPPED|WARN|WAIVED)|^RESULT|summary" "$OUT/quality.txt" | sed 's/^/    /'
  if ((rc != 0)); then fail "quality gate FAILED (see $OUT/quality.txt, $OUT/quality.json)"; else echo "  quality gate: PASS ($OUT/quality.txt)"; fi
}

scenario_quality_selftest() {
  python3 -I "$ROOT/tests/quality/selftest.py" --out "$OUT/quality-selftest" | tail -n 80 || fail "gate self-test failed"
  [[ ${PIPESTATUS[0]} -eq 0 ]] || fail "gate self-test failed (see output above)"
}

# Loudness normalization on the real SRT output (ADR 0002, issue #17). The control API only exists in `run` mode,
# so these scenarios play a TAMS playlist from the mock gateway (tests/mock_tams) instead of `play --file`.
# put_loudness API BODY LOG -> 0 when the server answered 200 with the requested `enabled`
put_loudness() {
  local code; rm -f "$3.body"
  code=$(curl -s -o "$3.body" -w '%{http_code}' -X PUT -H 'content-type: application/json' --data "$2" "$1/api/loudness")
  echo "$(date +%s.%N) PUT $2 -> $code $(cat "$3.body" 2>/dev/null)" >>"$3"
  [[ $code == 200 ]] || return 1
  python3 -I -c 'import json,sys; b=json.load(open(sys.argv[1])); sys.exit(0 if b.get("enabled")==json.loads(sys.argv[2])["enabled"] else 1)' "$3.body" "$2"
}

scenario_loudness() { # on | off | toggle
  local mode=$1 d="$OUT/loudness-$1" media="$OUT/loudness-media" secs=${E2E_LOUDNESS_ITEM_SECS:-20} ts port
  local tool=(python3 -I "$ROOT/tests/quality/tools/loudness_e2e.py")
  local on='{"enabled":true,"preset":"r128"}' off='{"enabled":false,"preset":"r128"}'
  for t in ffmpeg curl; do command -v "$t" >/dev/null || { fail "missing tool: $t"; return; }; done
  rm -rf "$d"; mkdir -p "$d"; ts="$d/capture.ts"
  "${tool[@]}" media "$media" --secs "$secs" >"$OUT/loudness-media.log" 2>&1 || { fail "media generation ($OUT/loudness-media.log)"; return; }
  "${tool[@]}" plan "$media" "$d" --secs "$secs" || { fail "plan"; return; }
  local ORIGIN HTTP_PORT EXPECT_SECS ITEM_SECS RAW_INTEGRATED_LUFS
  # shellcheck disable=SC1091
  source "$d/scenario.env"
  local api="http://127.0.0.1:$HTTP_PORT"
  echo "  playlist: 5 items x ${ITEM_SECS}s at -23/-17/-29/-17/-29 LUFS (as authored: about $RAW_INTEGRATED_LUFS LUFS integrated)"
  python3 -I "$ROOT/tests/mock_tams/mock_tams.py" --config "$d/mock.json" >"$d/mock.log" 2>&1 &
  local mpid=$!; PIDS+=("$mpid")
  for _ in $(seq 1 100); do grep -q MOCK_TAMS_READY "$d/mock.log" 2>/dev/null && break; kill -0 "$mpid" 2>/dev/null || break; sleep 0.1; done
  grep -q MOCK_TAMS_READY "$d/mock.log" || { fail "mock TAMS did not start: $(tail -n 3 "$d/mock.log")"; return; }
  port=$(free_port) || { fail "no port"; return; }
  start_receiver "$port" "$ts" "$d/recv.log" || { fail "receiver"; return; }
  local rpid=$RECV_PID t0
  t0=$(date +%s)
  # SCTE35_ENABLED=false: no cues in this playlist, so no idle PID 500 (tr.pid_error); SCTE-35 is covered by e2e-m3.
  # shellcheck disable=SC2086
  env -u CONTROL_API_TOKEN -u TAMS_API_TOKEN -u OSC_ACCESS_TOKEN -u TAMS_OSC_TOKEN_URL -u TAMS_ALLOW_GATEWAYS \
    HTTP_PORT="$HTTP_PORT" CONTROL_ADDR=127.0.0.1 TAMS_URL="$ORIGIN" TAMS_AUTH_MODE=none PLAYOUT_SKIP_FALLBACK=0 \
    SCTE35_ENABLED=false \
    $SERVER_CMD run --playlist "$d/playlist.json" --srt-uri "srt://127.0.0.1:$port?streamid=$STREAMID$EXTRA" >"$d/server.log" 2>&1 &
  local spid=$!; PIDS+=("$spid")
  local up=0
  for _ in $(seq 1 150); do curl -sf "$api/api/loudness" >/dev/null 2>&1 && { up=1; break; }; kill -0 "$spid" 2>/dev/null || break; sleep 0.1; done
  if ((up == 0)); then fail "GET /api/loudness not reachable (server log tail: $(tail -n 3 "$d/server.log" | tr '\n' ' '))"
  else
    case "$mode" in
      on)
        put_loudness "$api" "$on" "$d/puts.log" || fail "PUT /api/loudness enable rejected ($d/puts.log)"
        # the opener is at -23 LUFS, so enabling within it does not bias the integrated value
        (($(date +%s) - t0 < ITEM_SECS)) || fail "normalization enabled only after the first item ($(($(date +%s) - t0)) s)" ;;
      off)
        put_loudness "$api" "$off" "$d/puts.log" || fail "PUT /api/loudness disable rejected ($d/puts.log)" ;;
      toggle)
        # flip it live every 10 s for the whole run, so switches land inside items and around item boundaries
        ( k=0
          while kill -0 "$spid" 2>/dev/null; do
            body=$on; ((k % 2)) && body=$off
            put_loudness "$api" "$body" "$d/puts.log" || echo "PUT_FAILED $body" >>"$d/puts.log"
            k=$((k + 1)); sleep 10
          done ) &
        PIDS+=("$!") ;;
    esac
  fi
  curl -s "$api/api/loudness" >"$d/loudness.start.json" 2>/dev/null
  local limit=$((EXPECT_SECS * 2 + 60))
  if ! wait_pid "$spid" "$limit"; then fail "server did not exit within ${limit}s after the last item"; kill "$spid" 2>/dev/null
  else [[ $WAIT_RC -eq 0 ]] || fail "server exit code $WAIT_RC at end of playlist (expected 0)"; fi
  wait_pid "$rpid" 15 || { kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null; }
  kill "$mpid" 2>/dev/null; wait "$mpid" 2>/dev/null
  check_no_panic "$d/server.log"
  if [[ $mode == toggle ]]; then
    local n; n=$(grep -c ' PUT ' "$d/puts.log" 2>/dev/null); n=${n:-0}
    echo "  live toggles: $n PUT /api/loudness ($d/puts.log)"
    ((n >= 4)) || fail "only $n live toggles were sent (expected >= 4)"
    grep -q PUT_FAILED "$d/puts.log" && fail "a live PUT /api/loudness failed ($d/puts.log)"
  fi
  [[ -s "$ts" ]] || { fail "no data received"; return; }
  analyze "$ts" --expect-duration "$EXPECT_SECS" --duration-tol 1.0
  # Absolute -23 LUFS is only expected with normalization on. Off/toggle: the playlist is deliberately off target, so
  # audio.loudness is waived (shown as WAIVED, never PASS) and the scenario asserts its own checks below.
  # video.vbv_underflow is waived in all three: a pre-existing video encoder finding outside the loudness e2e (#17).
  printf '[waivers]\n"video.vbv_underflow" = "e2e loudness-%s: pre-existing video encoder finding, not in scope of the loudness e2e (#17); tracked in #29"\n' "$mode" >"$d/waivers.toml"
  [[ $mode == on ]] || printf '"audio.loudness" = "e2e loudness-%s: source playlist is deliberately not at -23 LUFS (normalization off for all or part of the run)"\n' "$mode" >>"$d/waivers.toml"
  local qg=(python3 -I "$ROOT/tests/quality/quality_gate.py" "$ts" --json "$d/quality.json" --text "$d/quality.txt" --markdown "$d/quality.md" --quiet --waivers "$d/waivers.toml")
  local want=()
  case "$mode" in
    on) want=(audio.loudness=PASS audio.true_peak=PASS) ;;
    off) qg+=(--reference "$media/reference.wav"); want=(audio.loudness_transparent=PASS audio.true_peak=PASS) ;;
    toggle)
      want=(tr.cc=PASS tr.pcr_discontinuity=PASS tr.pcr_repetition=PASS tr.pcr_accuracy=PASS tr.sync_loss=PASS audio.cadence=PASS video.cadence=PASS)
      command -v tsp >/dev/null && want+=(tsd.continuity=PASS) ;;
  esac
  # shellcheck disable=SC2086
  "${qg[@]}" ${E2E_QG_ARGS:-}
  local rc=$?
  grep -E "^\[(FAIL|SKIPPED|WARN|WAIVED)|^RESULT" "$d/quality.txt" | sed 's/^/    /'
  ((rc == 0)) || fail "quality gate FAILED ($d/quality.txt)"
  "${tool[@]}" expect "$d/quality.json" "${want[@]}" || fail "loudness-$mode expectations ($d/quality.json)"
  ((rc == 0)) && echo "  quality gate: PASS ($d/quality.txt)"
}

scenario_rejects_format() {
  local clip="$OUT/clip_640x360.mp4" port ts="$OUT/reject-format.ts"
  gen_clip "$clip" 2 640 360 || { fail "no clip"; return; }
  port=$(free_port) || { fail "no port"; return; }
  start_receiver "$port" "$ts" "$OUT/reject-format.recv.log" || { fail "receiver"; return; }
  local rpid=$RECV_PID
  start_server "$clip" "srt://127.0.0.1:$port?streamid=$STREAMID$EXTRA" "$OUT/reject-format.server.log"
  wait_pid "$SRV_PID" 30 || { fail "server hung on mismatching clip"; kill -9 "$SRV_PID" 2>/dev/null; }
  [[ ${WAIT_RC:-0} -ne 0 ]] || fail "server exited 0 on a 640x360 clip (must reject, ADR s11)"
  grep -qiE "640|360|resolution|format|mismatch|1280x720" "$OUT/reject-format.server.log" || fail "no clear format error in server log"
  check_no_panic "$OUT/reject-format.server.log"
  kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null
  echo "  server rc=${WAIT_RC:-?}; log tail: $(tail -n 2 "$OUT/reject-format.server.log" | tr '\n' ' ')"
}

scenario_rejects_broken() {
  local src="$OUT/clip_${CLIP_SECS}s.mp4" clip="$OUT/clip_broken.mp4" port ts="$OUT/reject-broken.ts"
  gen_clip "$src" "$CLIP_SECS" || { fail "no clip"; return; }
  # mp4 written without faststart: moov box is at the end, so cutting the file makes it unreadable
  head -c $(($(wc -c <"$src") / 2)) "$src" >"$clip"
  port=$(free_port) || { fail "no port"; return; }
  start_receiver "$port" "$ts" "$OUT/reject-broken.recv.log" || { fail "receiver"; return; }
  local rpid=$RECV_PID
  start_server "$clip" "srt://127.0.0.1:$port?streamid=$STREAMID$EXTRA" "$OUT/reject-broken.server.log"
  wait_pid "$SRV_PID" 30 || { fail "server hung on broken clip"; kill -9 "$SRV_PID" 2>/dev/null; }
  [[ ${WAIT_RC:-0} -ne 0 ]] || fail "server exited 0 on an unreadable clip"
  check_no_panic "$OUT/reject-broken.server.log"
  kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null
  echo "  server rc=${WAIT_RC:-?}; log tail: $(tail -n 2 "$OUT/reject-broken.server.log" | tr '\n' ' ')"
}

# Expand the group names in place, so `all quality` runs the four `all` scenarios and then `quality`.
SCEN=("$@"); ((${#SCEN[@]})) || SCEN=(all)
EXP=()
for s in "${SCEN[@]}"; do
  case "$s" in
    all) EXP+=(basic loop rejects-format rejects-broken) ;;
    loudness) EXP+=(loudness-on loudness-off loudness-toggle) ;;
    *) EXP+=("$s") ;;
  esac
done
SCEN=("${EXP[@]}")
for s in "${SCEN[@]}"; do
  CUR=$s
  echo "== scenario: $s"
  case "$s" in
    basic) scenario_basic ;;
    loop) scenario_loop ;;
    rejects-format) scenario_rejects_format ;;
    rejects-broken) scenario_rejects_broken ;;
    quality) scenario_quality ;;
    quality-selftest) scenario_quality_selftest ;;
    loudness-on) scenario_loudness on ;;
    loudness-off) scenario_loudness off ;;
    loudness-toggle) scenario_loudness toggle ;;
    *) echo "unknown scenario $s" >&2; exit 2 ;;
  esac
done

echo
if ((${#FAILS[@]})); then
  echo "E2E M1: FAIL"; printf '  - %s\n' "${FAILS[@]}"; exit 1
fi
echo "E2E M1: PASS (${SCEN[*]})"
