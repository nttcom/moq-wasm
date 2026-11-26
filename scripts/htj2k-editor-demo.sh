#!/usr/bin/env bash
# Runs the HTJ2K live highlight editor PoC on this machine: a VTS, a relay
# with a disk cache, ingest-gateway taking uncompressed RTP, clip-export, the
# examples' web server and a sender per camera. Ctrl-C stops all of them.
#
# Cameras are GStreamer test patterns unless HTJ2K_DEMO_CAMERAS names
# AVFoundation devices (macOS), `;`-separated, e.g.
#   HTJ2K_DEMO_CAMERAS="OBSBOT Meet 2 StreamCamera;test" scripts/htj2k-editor-demo.sh
# HTJ2K_DEMO_EDGE=1 splits the relay into an on-site one, holding the full
# tracks for clip-export, and a cloud one the editor reads, which uplink feeds
# with the proxies; the editor sends its exports over MoQT there.
# Needs OpenJPH 0.33+, Emscripten, GStreamer with x264 and ffmpeg (for devices).
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$REPO_ROOT"

DEMO_DIR="${HTJ2K_DEMO_DIR:-$REPO_ROOT/target/htj2k-demo}"
VTS_PORT="${HTJ2K_DEMO_VTS_PORT:-18081}"
RELAY_PORT="${HTJ2K_DEMO_RELAY_PORT:-14433}"
EXPORT_PORT="${HTJ2K_DEMO_EXPORT_PORT:-8090}"
WEB_PORT="${HTJ2K_DEMO_WEB_PORT:-15173}"
FIRST_RTP_PORT="${HTJ2K_DEMO_RTP_PORT:-5004}"
# ingest-gateway always listens for RTMP and SRT too; these keep it off the default ports.
RTMP_PORT="${HTJ2K_DEMO_RTMP_PORT:-19350}"
SRT_PORT="${HTJ2K_DEMO_SRT_PORT:-19000}"
CAMERAS="${HTJ2K_DEMO_CAMERAS:-test;test}"
EDGE="${HTJ2K_DEMO_EDGE:-}"
CLOUD_RELAY_PORT="${HTJ2K_DEMO_CLOUD_RELAY_PORT:-14463}"
CAMERA_PREFIX=anon/rtp/live
REQUEST_PREFIX=anon/exports
APPS_FILE=services/vts/apps.example.json
RELAY_APP_ID=11111111-2222-3333-4444-555555555555

mkdir -p "$DEMO_DIR/cache" "$DEMO_DIR/cloud-cache" "$DEMO_DIR/logs"
PIDS=()
cleanup() {
  for pid in "${PIDS[@]}"; do
    pkill -P "$pid" 2>/dev/null || true
    kill "$pid" 2>/dev/null || true
  done
}
trap cleanup EXIT INT TERM
start() {
  local name=$1
  shift
  "$@" >"$DEMO_DIR/logs/$name.log" 2>&1 &
  PIDS+=($!)
}

echo "building…"
cargo build -q --release -p ingest-gateway --features ingest-gateway/htj2k -p clip-export -p uplink
cargo build -q -p relay -p vts
cargo build -q -p auth-token --features cli
if [[ ! -f examples/browser/public/htj2k/decoder-simd.wasm ]]; then
  examples/browser/examples/htj2k-editor/wasm/build.sh
fi
if [[ ! -f sdk/js/js/pkg/moqt_bg.wasm ]]; then
  npm --prefix examples/browser run wasm:dev
fi

# One raw/90000 section per camera, 1080p30 4:2:2, on consecutive even ports.
SDP="$DEMO_DIR/cameras.sdp"
printf 'v=0\no=- 0 0 IN IP4 127.0.0.1\ns=htj2k-demo\nc=IN IP4 127.0.0.1\nt=0 0\n' >"$SDP"
IFS=';' read -r -a SOURCES <<<"$CAMERAS"
for index in "${!SOURCES[@]}"; do
  port=$((FIRST_RTP_PORT + 2 * index))
  pt=$((96 + index))
  printf 'm=video %d RTP/AVP %d\na=rtpmap:%d raw/90000\na=fmtp:%d sampling=YCbCr-4:2:2; width=1920; height=1080; depth=8; colorimetry=BT709-2; exactframerate=30\n' \
    "$port" "$pt" "$pt" "$pt" >>"$SDP"
done

secret=$(python3 -c 'import json, sys; print(next(app["secret"] for app in json.load(open(sys.argv[1])) if app["appId"] == sys.argv[2]))' "$APPS_FILE" "$RELAY_APP_ID")
relay_token=$(AUTH_TOKEN_SECRET="$secret" ./target/debug/auth-token --app-id "$RELAY_APP_ID" --publish "" --subscribe "" --ttl 8760h)

start vts env VTS_PORT="$VTS_PORT" VTS_APPS_FILE="$APPS_FILE" ./target/debug/vts
sleep 1
start relay env RELAY_PORT="$RELAY_PORT" RELAY_DISK_CACHE_DIR="$DEMO_DIR/cache" \
  AUTH_VTS_URL="http://127.0.0.1:$VTS_PORT/verify" AUTH_RELAY_TOKEN="$relay_token" \
  RELAY_MOQT_VERSIONS=draft-18,draft-14 ./target/debug/relay
if [[ -n "$EDGE" ]]; then
  start cloud-relay env RELAY_PORT="$CLOUD_RELAY_PORT" RELAY_DISK_CACHE_DIR="$DEMO_DIR/cloud-cache" \
    AUTH_VTS_URL="http://127.0.0.1:$VTS_PORT/verify" AUTH_RELAY_TOKEN="$relay_token" \
    RELAY_MOQT_VERSIONS=draft-18,draft-14 ./target/debug/relay
fi
sleep 3
start ingest-gateway ./target/release/ingest-gateway listen --rtp-sdp "$SDP" \
  --moqt-url "moqt://127.0.0.1:$RELAY_PORT" --insecure-skip-tls-verify \
  --rtmp-addr "127.0.0.1:$RTMP_PORT" --srt-addr "127.0.0.1:$SRT_PORT"
if [[ -n "$EDGE" ]]; then
  start uplink ./target/release/uplink --source-url "moqt://127.0.0.1:$RELAY_PORT" \
    --target-url "moqt://127.0.0.1:$CLOUD_RELAY_PORT" --insecure-skip-tls-verify --namespace "$CAMERA_PREFIX"
  start clip-export ./target/release/clip-export --moqt-url "moqt://127.0.0.1:$RELAY_PORT" \
    --publish-url "moqt://127.0.0.1:$CLOUD_RELAY_PORT" --request-namespace "$REQUEST_PREFIX" \
    --insecure-skip-tls-verify --http-addr "127.0.0.1:$EXPORT_PORT"
  EDITOR_RELAY_PORT=$CLOUD_RELAY_PORT
  EXPORT_SETTING=$REQUEST_PREFIX
else
  start clip-export ./target/release/clip-export --moqt-url "moqt://127.0.0.1:$RELAY_PORT" \
    --insecure-skip-tls-verify --http-addr "127.0.0.1:$EXPORT_PORT"
  EDITOR_RELAY_PORT=$RELAY_PORT
  EXPORT_SETTING=http://127.0.0.1:$EXPORT_PORT
fi
start web bash -c "cd examples/browser && exec ../../node_modules/.bin/vite --port $WEB_PORT --strictPort --host 127.0.0.1"

for index in "${!SOURCES[@]}"; do
  source=${SOURCES[$index]}
  port=$((FIRST_RTP_PORT + 2 * index))
  pt=$((96 + index))
  number=$((index + 1))
  if [[ "$source" == test ]]; then
    # Alternately a still and a moving picture, so slow motion shows.
    patterns=(smpte "ball background-color=0xff1d3557 foreground-color=0xffffd166")
    # shellcheck disable=SC2086
    start "camera$number" gst-launch-1.0 -q videotestsrc is-live=true pattern=${patterns[$((index % 2))]} \
      ! video/x-raw,width=1920,height=1080,framerate=30/1 \
      ! textoverlay text="CAM $number" font-desc="Sans 64" valignment=top halignment=left \
      ! clockoverlay halignment=right valignment=top font-desc="Sans 48" time-format="%H:%M:%S" \
      ! videoconvert ! video/x-raw,format=UYVY ! rtpvrawpay pt="$pt" mtu=8900 \
      ! udpsink host=127.0.0.1 port="$port"
  else
    # By name, since GStreamer's AVFoundation indexes change from run to run.
    start "camera$number" bash -c "ffmpeg -hide_banner -loglevel error -f avfoundation -framerate 30 \
      -pixel_format uyvy422 -i '$source:none' \
      -vf 'scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:(ow-iw)/2:(oh-ih)/2,fps=30' \
      -pix_fmt uyvy422 -f rawvideo - </dev/null | gst-launch-1.0 -q fdsrc \
      ! rawvideoparse width=1920 height=1080 format=uyvy framerate=30/1 \
      ! rtpvrawpay pt=$pt mtu=8900 ! udpsink host=127.0.0.1 port=$port"
  fi
done

spki=$(node -e "const {X509Certificate,createHash}=require('crypto');const c=new X509Certificate(require('fs').readFileSync('services/relay/keys/cert.pem','utf8'));console.log(createHash('sha256').update(c.publicKey.export({type:'spki',format:'der'})).digest('base64'))")
url="http://127.0.0.1:$WEB_PORT/moq-wasm/examples/htj2k-editor/?relay=https://127.0.0.1:$EDITOR_RELAY_PORT&export=$EXPORT_SETTING&cameras=$CAMERA_PREFIX"
CHROME_BIN="${CHROME_BIN:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
chrome_args=(--user-data-dir="$DEMO_DIR/chrome" --no-first-run "--origin-to-force-quic-on=127.0.0.1:$EDITOR_RELAY_PORT"
  "--ignore-certificate-errors-spki-list=$spki" "$url")
echo
echo "logs:   $DEMO_DIR/logs"
echo "editor: $url"
if [[ -x "$CHROME_BIN" ]]; then
  "$CHROME_BIN" "${chrome_args[@]}" >"$DEMO_DIR/logs/chrome.log" 2>&1 &
  PIDS+=($!)
  echo "Chrome started with the relay's certificate trusted."
else
  echo "open the editor in Chrome started with: ${chrome_args[*]}"
fi
echo "Ctrl-C stops the demo."
wait
