#!/usr/bin/env bash
# Generate a 1280x720@25 H.264 / AAC 48 kHz stereo MP4 test clip with a burned-in
# frame counter and a 440 Hz tone. Usage: gen-test-clip.sh OUT.mp4 [SECONDS=10] [FREQ_HZ=440]
# Env overrides: WIDTH, HEIGHT (negative tests), VOLUME (sine amplitude, default 0.3 = about -11 LUFS;
# 0.0771 gives -23 LUFS integrated, the EBU R128 target used by the quality gate).
# PATTERN (videotestsrc pattern, default smpte; e.g. red/green/blue for distinct solid-colour clips) and
# LABEL (large burned-in text at the top, e.g. "CLIP A 660Hz") make clips distinguishable (used by e2e-m2).
set -euo pipefail
out="${1:?usage: $0 OUT.mp4 [SECONDS] [FREQ_HZ]}"
secs="${2:-10}"
freq="${3:-440}"
overlay=()
[[ -n "${LABEL:-}" ]] && overlay=(! textoverlay text="$LABEL" halignment=center valignment=top font-desc="Sans Bold 56")
# Burned-in frame counter; skipped (cosmetic) when the pango plugin is not installed.
counter=()
if gst-inspect-1.0 timeoverlay >/dev/null 2>&1; then
  counter=(! timeoverlay time-mode=buffer-count halignment=center valignment=center font-desc="Sans Bold 72")
else
  echo "warning: timeoverlay not available, clip has no frame counter" >&2
  overlay=()
fi
W="${WIDTH:-1280}"; H="${HEIGHT:-720}"
vframes=$((secs * 25))
abufs=$(( secs * 48000 / 1024 ))   # 1024 samples per audio buffer
mkdir -p "$(dirname "$out")"
gst-launch-1.0 -q \
  videotestsrc pattern="${PATTERN:-smpte}" num-buffers="$vframes" is-live=false \
    ! "video/x-raw,width=$W,height=$H,framerate=25/1,format=I420" \
    ${overlay[@]+"${overlay[@]}"} \
    ${counter[@]+"${counter[@]}"} \
    ! x264enc bitrate=3000 key-int-max=25 bframes=0 tune=zerolatency speed-preset=veryfast \
    ! "video/x-h264,profile=main" ! h264parse ! queue ! mux. \
  audiotestsrc wave=sine freq="$freq" volume="${VOLUME:-0.3}" samplesperbuffer=1024 num-buffers="$abufs" is-live=false \
    ! "audio/x-raw,rate=48000,channels=2" ! audioconvert ! avenc_aac bitrate=128000 ! aacparse ! queue ! mux. \
  mp4mux name=mux faststart=false ! filesink location="$out"
echo "wrote $out"
ffprobe -v error -show_entries stream=codec_name,width,height,r_frame_rate,sample_rate,channels:format=duration -of compact "$out"
