#!/usr/bin/env bash
# Image smoke test (issue #36): run the *built runtime image* (Debian trixie, its own GStreamer) and fail unless the
# playout engine reaches `Playing` and keeps the SRT output flowing. CI runs on ubuntu-latest with a different
# GStreamer, so only this test sees what ships.
#
# Usage: scripts/smoke-image.sh [IMAGE]          (default IMAGE: open-playout:smoke)
#
# What it does (Linux, `docker run --network host`):
#   1. builds IMAGE from the repo Dockerfile if it does not exist locally (or SMOKE_BUILD=1)
#   2. makes a 20 s 1280x720@25 H.264/AAC clip with ffmpeg and serves it from the mock TAMS gateway
#      (tests/mock_tams, on the host) as one looping playlist item
#   3. starts an SRT listener in a second container of the same image (gst-launch-1.0 srtsrc -> filesink)
#   4. starts the image the way the block runs it (entrypoint, `run`, env config, initial PLAYOUT_PLAYLIST_JSON)
# and fails if, within SMOKE_TIMEOUT seconds:
#   - GET /ready does not answer 200,
#   - the engine never logs its periodic status line with `state=Playing` (the engine PlayState,
#     crates/playout-server/src/main.rs `drive()`; PlayState::Playing = "a clip is on air"),
#   - GET /status never shows the playlist item on air (`on_air.slot.item_id`) with `now_ns` advancing,
#   - the logs contain `panicked` at any point, or the container exits;
# and then, during a further SMOKE_HOLD seconds, if the container stops, a panic appears, or the received TS stops
# growing (a dead engine thread can leave a stale `Playing` behind, the output cannot fake bytes).
#
# Needs: docker, python3, ffmpeg + ffprobe (clip and mock segmenter), curl.
# Env: SMOKE_BUILD=1 force `docker build`; SMOKE_TIMEOUT (default 90); SMOKE_HOLD (default 20);
#      SMOKE_OUT output dir (default target/smoke-image).
# Exit: 0 pass, 1 fail, 2 missing tool.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${1:-open-playout:smoke}"
TIMEOUT="${SMOKE_TIMEOUT:-90}"
HOLD="${SMOKE_HOLD:-20}"
OUT="${SMOKE_OUT:-$ROOT/target/smoke-image}"
ITEM_ID="smoke-1"
FLOW_ID="5a0e0000-0000-4000-8000-000000000036"
CLIP_SECS=20
TAG="smoke-$$"
SRV="$TAG-playout"
RCV="$TAG-recv"

for tool in docker python3 ffmpeg ffprobe curl; do
  command -v "$tool" >/dev/null || { echo "smoke: missing tool: $tool" >&2; exit 2; }
done

rm -rf "$OUT"
mkdir -p "$OUT/recv"
LOG="$OUT/server.log"
MOCK_PID=""
RESULT=1

log() { echo "smoke: $*"; }
fail() { echo "smoke: FAIL: $*" >&2; exit 1; }

# Strip ANSI colour codes (tracing may colour field names even when not on a tty).
server_log() { docker logs "$SRV" 2>&1 | sed 's/\x1b\[[0-9;]*m//g' >"$LOG" || true; }

cleanup() {
  set +e
  server_log
  if ((RESULT != 0)); then
    echo "----- playout container logs ($SRV) -----" >&2
    cat "$LOG" >&2
    echo "----- receiver container logs ($RCV) -----" >&2
    docker logs "$RCV" >&2 2>&1
    echo "----- mock TAMS log -----" >&2
    tail -n 40 "$OUT/mock.log" >&2 2>/dev/null
    echo "-----" >&2
  fi
  docker rm -f "$SRV" "$RCV" >/dev/null 2>&1
  [[ -n "$MOCK_PID" ]] && kill "$MOCK_PID" 2>/dev/null
  if ((RESULT == 0)); then log "PASS"; else echo "smoke: FAILED (logs above, files in $OUT)" >&2; fi
}
trap cleanup EXIT

free_port() { python3 -I -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }

running() { [[ "$(docker inspect -f '{{.State.Running}}' "$SRV" 2>/dev/null)" == "true" ]]; }

check_alive() { # fail on a panic in the logs or a stopped container
  server_log
  if grep -q 'panicked' "$LOG"; then fail "the server panicked: $(grep -m1 'panicked' "$LOG")"; fi
  running || fail "the playout container is not running (exit code $(docker inspect -f '{{.State.ExitCode}}' "$SRV" 2>/dev/null))"
}

capture_bytes() { stat -c %s "$OUT/recv/capture.ts" 2>/dev/null || echo 0; }

# --- image -------------------------------------------------------------------------------------------------------
if [[ "${SMOKE_BUILD:-0}" == "1" ]] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  log "building $IMAGE from $ROOT/Dockerfile"
  DOCKER_BUILDKIT=1 docker build -t "$IMAGE" "$ROOT"
fi
log "image $IMAGE: $(docker run --rm --entrypoint gst-inspect-1.0 "$IMAGE" --version | tail -n 1)"

# --- media + mock TAMS -------------------------------------------------------------------------------------------
log "generating a ${CLIP_SECS}s 1280x720@25 H.264/AAC test clip"
ffmpeg -hide_banner -loglevel error -y \
  -f lavfi -i "testsrc2=size=1280x720:rate=25" -f lavfi -i "sine=frequency=440:sample_rate=48000" \
  -t "$CLIP_SECS" -map 0:v -map 1:a \
  -c:v libx264 -profile:v main -pix_fmt yuv420p -g 25 -bf 0 -b:v 3M \
  -c:a aac -ar 48000 -ac 2 -b:a 128k "$OUT/clip.mp4"

cat >"$OUT/mock.json" <<EOF
{"host": "127.0.0.1", "port": 0, "default_limit": 10,
 "auth": {"mode": "none"}, "presign": {"ttl_s": 300},
 "flows": [{"id": "$FLOW_ID", "label": "smoke", "source": "$OUT/clip.mp4", "segment_secs": 2, "epoch_s": 1000}],
 "faults": {}}
EOF
python3 -I "$ROOT/tests/mock_tams/mock_tams.py" --config "$OUT/mock.json" --work-dir "$OUT/mock_work" >"$OUT/mock.log" 2>&1 &
MOCK_PID=$!
ORIGIN=""
for _ in $(seq 1 300); do
  ORIGIN=$(sed -n 's/^MOCK_TAMS_READY \(.*\)$/\1/p' "$OUT/mock.log" 2>/dev/null | head -n 1)
  [[ -n "$ORIGIN" ]] && break
  kill -0 "$MOCK_PID" 2>/dev/null || break
  sleep 0.1
done
[[ -n "$ORIGIN" ]] || fail "mock TAMS did not start"
log "mock TAMS at $ORIGIN"

PLAYLIST=$(printf '{"id":"smoke","revision":1,"name":"image smoke test","loop":true,"items":[{"id":"%s","title":"smoke","tams":{"store":"%s","flow_id":"%s","timerange":"[1000:0_%d:0)"}}]}' \
  "$ITEM_ID" "$ORIGIN" "$FLOW_ID" $((1000 + CLIP_SECS)))

# --- SRT listener (same image, so no SRT tooling is needed on the host) -----------------------------------------
SRT_PORT=$(free_port)
HTTP_PORT=$(free_port)
docker run -d --name "$RCV" --network host --user "$(id -u):$(id -g)" -v "$OUT/recv:/recv" \
  --entrypoint gst-launch-1.0 "$IMAGE" \
  -q srtsrc "uri=srt://127.0.0.1:$SRT_PORT?mode=listener" ! filesink location=/recv/capture.ts >/dev/null
sleep 1
[[ "$(docker inspect -f '{{.State.Running}}' "$RCV")" == "true" ]] || fail "SRT listener container did not start"

# --- the image under test ----------------------------------------------------------------------------------------
log "starting $IMAGE (SRT caller -> 127.0.0.1:$SRT_PORT, HTTP 127.0.0.1:$HTTP_PORT)"
docker run -d --name "$SRV" --network host \
  -e PLAYOUT_SRT_URI="srt://127.0.0.1:$SRT_PORT?streamid=smoke" \
  -e PLAYOUT_PLAYLIST_JSON="$PLAYLIST" \
  -e TAMS_URL="$ORIGIN" -e TAMS_AUTH_MODE=none \
  -e HTTP_PORT="$HTTP_PORT" -e CONTROL_ADDR=127.0.0.1 \
  -e RUST_LOG=info -e NO_COLOR=1 \
  "$IMAGE" >/dev/null
API="http://127.0.0.1:$HTTP_PORT"

deadline=$((SECONDS + TIMEOUT))
ready=0 playing=0 on_air=0 last_now=""
while ((SECONDS < deadline)); do
  check_alive
  if ((ready == 0)) && curl -fsS -o /dev/null "$API/ready" 2>/dev/null; then
    ready=1; log "/ready = 200 after ${SECONDS}s"
  fi
  if ((playing == 0)) && grep -q 'state=Playing' "$LOG"; then
    playing=1; log "engine status: $(grep 'state=Playing' "$LOG" | head -n 1 | sed 's/.*\(state=.*\)/\1/')"
  fi
  if ((ready == 1 && on_air == 0)) && curl -fsS -o "$OUT/status.json" "$API/status" 2>/dev/null; then
    read -r item now < <(python3 -I -c 'import json,sys; v=json.load(open(sys.argv[1])); s=v.get("on_air") or {}; print((s.get("slot") or {}).get("item_id") or "-", v.get("now_ns", 0))' "$OUT/status.json") || item="-" now=0
    if [[ "$item" == "$ITEM_ID" && -n "$last_now" && "$now" -gt "$last_now" ]]; then
      on_air=1; log "/status: on_air.slot.item_id=$item, now_ns advancing ($last_now -> $now)"
    fi
    last_now=$now
  fi
  ((ready && playing && on_air)) && break
  sleep 1
done
((ready)) || fail "GET /ready did not answer 200 within ${TIMEOUT}s"
((playing)) || fail "the engine did not report state=Playing within ${TIMEOUT}s (last status: $(grep ' status ' "$LOG" | tail -n 1))"
((on_air)) || fail "GET /status did not show item $ITEM_ID on air with advancing now_ns within ${TIMEOUT}s"

# --- hold: still alive, still emitting ---------------------------------------------------------------------------
b0=$(capture_bytes)
log "holding ${HOLD}s; received so far: $b0 bytes"
sleep "$HOLD"
check_alive
b1=$(capture_bytes)
((b1 > b0)) || fail "SRT output stopped: received TS did not grow during ${HOLD}s ($b0 -> $b1 bytes)"
last=$(grep ' status ' "$LOG" | tail -n 1) || true
log "received TS grew $b0 -> $b1 bytes; last engine status: ${last##* status }"
docker stop -t 5 "$RCV" >/dev/null 2>&1 || true
ffprobe -v error -show_entries stream=codec_name,width,height,sample_rate,channels -of compact "$OUT/recv/capture.ts" >"$OUT/capture.probe" \
  || fail "ffprobe cannot read the received TS"
cat "$OUT/capture.probe"
grep -q 'codec_name=h264' "$OUT/capture.probe" || fail "no H.264 stream in the received TS"
grep -q 'codec_name=aac' "$OUT/capture.probe" || fail "no AAC stream in the received TS"
RESULT=0
