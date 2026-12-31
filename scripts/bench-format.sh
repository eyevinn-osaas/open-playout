#!/usr/bin/env bash
# Real-time check of the program pipeline for one PlayoutFormat (issue #10).
# Plays a looping clip of that format through the real server into a local SRT listener, samples
# the server's RSS, and counts "behind real time" warnings (program input backlog/drops).
# Usage: bench-format.sh SERVER_BIN CPUS [FORMAT=1920x1080@50] [KBPS=8000] [SECS=60]
#   CPUS: taskset list, e.g. 0 (1 vCPU) or 0,1 (2 vCPU)
# Env: CLIP (default: generated 12 s testsrc2+noise clip, needs ffmpeg), PORT (default 9000),
#      PLAYOUT_X264_PRESET (passed through), OUT (default /tmp/bench-format)
set -euo pipefail
bin=${1:?server binary}; cpus=${2:?cpus}; fmt=${3:-1920x1080@50}; kbps=${4:-8000}; secs=${5:-60}
out=${OUT:-/tmp/bench-format}; port=${PORT:-9000}; mkdir -p "$out"
w=${fmt%%x*}; rest=${fmt#*x}; h=${rest%%@*}; fps=${fmt#*@}
clip=${CLIP:-$out/clip_${w}x${h}_${fps}.mp4}
if [[ ! -f $clip ]]; then
  ffmpeg -loglevel error -y -f lavfi -i "testsrc2=s=${w}x${h}:r=${fps},noise=alls=6:allf=t" \
    -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 12 -ac 2 \
    -c:v libx264 -preset veryfast -b:v "${kbps}k" -maxrate "${kbps}k" -bufsize "$((kbps / 2))k" -g "$((${fps%%/*} * 2))" \
    -pix_fmt yuv420p -c:a aac -b:a 128k "$clip"
fi
tag="${fmt//[@\/]/_}_cpu${cpus//,/-}_${PLAYOUT_X264_PRESET:-default}"
gst-launch-1.0 -q srtsrc uri="srt://127.0.0.1:$port?mode=listener" ! tsdemux ! fakesink >"$out/$tag.recv.log" 2>&1 &
recv=$!
sleep 1
RUST_LOG=${RUST_LOG:-info} taskset -c "$cpus" "$bin" play --file "$clip" --loop --format "$fmt" \
  --video-bitrate "$kbps" --srt-uri "srt://127.0.0.1:$port?streamid=bench" >"$out/$tag.server.log" 2>&1 &
srv=$!
trap 'kill $srv $recv 2>/dev/null || true' EXIT
: >"$out/$tag.rss"
for ((t = 0; t < secs; t += 2)); do
  sleep 2
  kill -0 "$srv" 2>/dev/null || { echo "server exited early" >&2; break; }
  echo "$((t + 2)) $(awk '/VmRSS/{print int($2/1024)}' /proc/$srv/status)" >>"$out/$tag.rss"
done
cpu=$(awk '{print ($14+$15)/100}' /proc/$srv/stat 2>/dev/null || echo "?")
behind=$(grep -c "behind real time" "$out/$tag.server.log" || true)
resync=$(grep -c "fell behind the clock" "$out/$tag.server.log" || true)
panics=$(grep -ciE "panicked at" "$out/$tag.server.log" || true)
rss=$(awk 'NR==1{a=$2} {b=$2; if($2>m)m=$2} END{printf "%s->%s (max %s)", a, b, m}' "$out/$tag.rss")
echo "format=$fmt kbps=$kbps cpus=$cpus preset=${PLAYOUT_X264_PRESET:-default} secs=$secs rss_mib=$rss cpu_s=$cpu behind_warnings=$behind resyncs=$resync panics=$panics"
grep -m3 "behind real time" "$out/$tag.server.log" | sed 's/^/  /' || true
