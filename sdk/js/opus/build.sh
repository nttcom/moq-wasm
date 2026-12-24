#!/usr/bin/env bash
# Builds opus_dred_encoder.wasm and opus_dred_decoder.wasm next to this script
# from libopus and opus_dred.c, with emscripten in a pinned image (needs curl
# and Docker). The modules are committed; CI runs this script and fails when
# they differ (docs/architecture/decisions/libopus.md).
set -euo pipefail

OPUS_VERSION=1.5.2
OPUS_SHA256=65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1
OPUS_URL="https://downloads.xiph.org/releases/opus/opus-${OPUS_VERSION}.tar.gz"
EMSDK_IMAGE=emscripten/emsdk:7.0.5@sha256:b65cf3fb6a6737d45401458342164e1e5a1f20b5917bc4dc6c445bae6a0f10c1

ENCODER_EXPORTS=_malloc,_free,_dred_encoder_create,_dred_encoder_encode,_dred_encoder_destroy
DECODER_EXPORTS=_malloc,_free,_dred_decoder_create,_dred_decoder_destroy,_dred_packet_samples,_dred_packet_has_lbrr,_dred_decoder_decode,_dred_decoder_decode_fec,_dred_decoder_conceal,_dred_decoder_parse,_dred_decoder_recover

dir="$(cd "$(dirname "$0")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

curl -fsSL -o "$work/opus.tar.gz" "$OPUS_URL"
actual="$( (sha256sum "$work/opus.tar.gz" 2>/dev/null || shasum -a 256 "$work/opus.tar.gz") | cut -d' ' -f1)"
if [ "$actual" != "$OPUS_SHA256" ]; then
  echo "opus-${OPUS_VERSION}.tar.gz has SHA-256 $actual, expected $OPUS_SHA256" >&2
  exit 1
fi
tar -xzf "$work/opus.tar.gz" -C "$work"
cp "$dir/opus_dred.c" "$work/"

docker run --rm -u "$(id -u):$(id -g)" -e EM_CACHE=/tmp/emcache -v "$work:/build" -w /build "$EMSDK_IMAGE" \
  bash -euo pipefail -c "
    emcmake cmake -S opus-${OPUS_VERSION} -B opus-build -DCMAKE_BUILD_TYPE=Release -DOPUS_DRED=ON \
      -DOPUS_STACK_PROTECTOR=OFF -DOPUS_FORTIFY_SOURCE=OFF -DOPUS_DISABLE_INTRINSICS=ON -DCMAKE_C_FLAGS=-msimd128 >/dev/null
    cmake --build opus-build -j \"\$(nproc)\" >/dev/null
    link() {
      emcc -O3 -msimd128 opus_dred.c -Iopus-${OPUS_VERSION}/include opus-build/libopus.a -o \"opus_dred_\$1.wasm\" \
        --no-entry -sSTANDALONE_WASM -sALLOW_MEMORY_GROWTH -sSTACK_SIZE=1MB -sEXPORTED_FUNCTIONS=\"\$2\"
    }
    link encoder ${ENCODER_EXPORTS}
    link decoder ${DECODER_EXPORTS}
  "
cp "$work/opus_dred_encoder.wasm" "$work/opus_dred_decoder.wasm" "$dir/"
