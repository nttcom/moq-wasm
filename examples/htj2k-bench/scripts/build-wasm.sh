#!/usr/bin/env bash
# Builds the OpenJPH decoder to WebAssembly, with and without WASM SIMD,
# into web/decoder-{simd,scalar}.{mjs,wasm}. Requires Emscripten (emcmake).
set -euo pipefail
cd "$(dirname "$0")/.."
OPENJPH_VERSION=0.33.0
if [ ! -d build/OpenJPH ]; then
  git clone --quiet --depth 1 --branch "$OPENJPH_VERSION" https://github.com/aous72/OpenJPH.git build/OpenJPH
fi
for variant in simd scalar; do
  disable_simd=$([ "$variant" = simd ] && echo OFF || echo ON)
  mkdir -p "build/$variant"
  (cd "build/$variant" &&
    emcmake cmake ../../wasm -DCMAKE_BUILD_TYPE=Release -DOJPH_SRC="$PWD/../OpenJPH" -DOJPH_DISABLE_SIMD="$disable_simd" >/dev/null &&
    emmake make -j8 decoder >/dev/null)
  cp "build/$variant/decoder.mjs" "web/decoder-$variant.mjs"
  cp "build/$variant/decoder.wasm" "web/decoder-$variant.wasm"
done
echo "built web/decoder-{simd,scalar}"
