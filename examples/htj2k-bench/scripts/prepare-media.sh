#!/usr/bin/env bash
# Prepares the benchmark sequences in web/data/:
#   crowd_full / crowd_proxy  from the Xiph crowd_run 1080p50 test sequence (first 30 frames)
#   cam_full / cam_proxy      from 30 frames of a local camera (macOS AVFoundation device 0)
# Pass --no-camera to skip the camera. Requires ffmpeg, curl and OpenJPH (ojph_compress).
set -euo pipefail
cd "$(dirname "$0")/.."
mkdir -p media web/data
FULL_QSTEP=0.016
PROXY_QSTEP=0.12
FRAMES=30

if [ ! -f media/crowd.yuv ]; then
  # The first ~60 frames; the truncated y4m is still readable by ffmpeg.
  curl -sS -r 0-190000000 -o media/crowd.y4m https://media.xiph.org/video/derf/y4m/crowd_run_1080p50.y4m
  ffmpeg -hide_banner -loglevel error -y -i media/crowd.y4m -frames:v $FRAMES -pix_fmt yuv422p -f rawvideo media/crowd.yuv
fi
if [ "${1:-}" != "--no-camera" ] && [ ! -f media/cam.yuv ]; then
  # -fps_mode passthrough: AVFoundation timestamps otherwise make ffmpeg duplicate frames without bound.
  ffmpeg -hide_banner -loglevel error -y -f avfoundation -framerate 30 -video_size 1920x1080 -pixel_format uyvy422 \
    -i "0:none" -fps_mode passthrough -frames:v $FRAMES -pix_fmt yuv422p -f rawvideo media/cam.yuv </dev/null
fi

for name in crowd cam; do
  [ -f "media/$name.yuv" ] || continue
  ffmpeg -hide_banner -loglevel error -y -f rawvideo -pix_fmt yuv422p -s 1920x1080 -i "media/$name.yuv" \
    -frames:v $FRAMES -vf "scale=480:270:flags=area" -pix_fmt yuv422p -f rawvideo "media/${name}_small.yuv"
  python3 scripts/pack.py "media/$name.yuv" 1920 1080 $FULL_QSTEP "web/data/${name}_full.bin" $FRAMES
  python3 scripts/pack.py "media/${name}_small.yuv" 480 270 $PROXY_QSTEP "web/data/${name}_proxy.bin" $FRAMES
done
