#!/usr/bin/env bash
# Milestone 1 end-to-end verification: local file -> MPEG-TS over SRT (caller) -> listener -> analysis.
#
# Usage: scripts/e2e-m1.sh [scenario ...]      (default: all)
# Scenarios:
#   basic          play a short clip once; TS valid, duration ~= clip, server exits 0 at EOF
#   loop           --loop for > 3 clip lengths; no CC/PCR/PTS discontinuity across loop boundaries
#   rejects-format a 640x360 clip must be rejected (ADR 0001 s11) with non-zero exit and a clear error
#   rejects-broken a truncated/corrupt clip must fail cleanly (non-zero, no panic, no hang)
#   quality        (opt-in, not part of `all`) play a -23 LUFS clip once and run the broadcast quality gate
#                  (tests/quality/quality_gate.py: ETSI TR 101 290, H.264 conformance, EBU R128, A/V sync,
#                  SCTE-35) on the captured TS; reports in $OUT/quality.{json,txt,md}; non-zero on FAIL
#   quality-selftest  (opt-in) the gate's own self-test: a golden stream must pass and ~40 deliberately
#                  broken streams must fail for the right reason (needs ffmpeg; no server involved)
#
# Env:
#   PLAYOUT_BIN      server binary (default target/debug/playout-server; built with cargo if missing)
#   E2E_OUT          output dir (default target/e2e)
#   E2E_PORT         SRT listener port (default: random free UDP port in 20000-30000)
#   E2E_STREAMID     SRT streamid (default e2e-m1)
#   E2E_CLIP_SECS    clip length for basic (default 10); loop uses E2E_LOOP_CLIP_SECS (default 6)
#   E2E_SRT_PARAMS   extra query params appended to the srt URI (e.g. "&latency=200")
#   E2E_QG_ARGS      extra arguments for quality_gate.py (e.g. "--strict --waivers tests/quality/waivers.toml")
#   E2E_QUALITY_SECS clip length for the quality scenario (default 24: >= 12 GOPs of 2 s for A/V drift stats)
#   E2E_SERVER_CMD   override server command (default "$PLAYOUT_BIN"); invoked as
#                    $E2E_SERVER_CMD play --file F --srt-uri URI [--loop]   (used to self-test the harness)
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
  # shellcheck disable=SC2086
  python3 -I "$ROOT/tests/quality/quality_gate.py" "$ts" --reference "$clip" \
    --json "$OUT/quality.json" --text "$OUT/quality.txt" --markdown "$OUT/quality.md" --quiet ${E2E_QG_ARGS:-}
  local rc=$?
  grep -E "^\[(FAIL|SKIPPED|WARN)|^RESULT|summary" "$OUT/quality.txt" | sed 's/^/    /'
  if ((rc != 0)); then fail "quality gate FAILED (see $OUT/quality.txt, $OUT/quality.json)"; else echo "  quality gate: PASS ($OUT/quality.txt)"; fi
}

scenario_quality_selftest() {
  python3 -I "$ROOT/tests/quality/selftest.py" --out "$OUT/quality-selftest" | tail -n 80 || fail "gate self-test failed"
  [[ ${PIPESTATUS[0]} -eq 0 ]] || fail "gate self-test failed (see output above)"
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

SCEN=("$@"); [[ ${#SCEN[@]} -eq 0 || "${SCEN[0]}" == all ]] && SCEN=(basic loop rejects-format rejects-broken)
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
    *) echo "unknown scenario $s" >&2; exit 2 ;;
  esac
done

echo
if ((${#FAILS[@]})); then
  echo "E2E M1: FAIL"; printf '  - %s\n' "${FAILS[@]}"; exit 1
fi
echo "E2E M1: PASS (${SCEN[*]})"
