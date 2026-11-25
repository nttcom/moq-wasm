#!/usr/bin/env bash
# Builds the OpenJPH decoder to WebAssembly with WASM SIMD into
# examples/browser/public/htj2k/decoder-simd.{mjs,wasm}, where the editor loads
# it from. Requires Emscripten (emcmake).
set -euo pipefail
WASM_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$WASM_DIR/../../../../.." && pwd)
BUILD_DIR="$REPO_ROOT/examples/browser/node_modules/.cache/htj2k-decoder"
OUT_DIR="$REPO_ROOT/examples/browser/public/htj2k"
OPENJPH_VERSION=0.33.0
if [ ! -d "$BUILD_DIR/OpenJPH" ]; then
  git -c advice.detachedHead=false clone --quiet --depth 1 --branch "$OPENJPH_VERSION" https://github.com/aous72/OpenJPH.git "$BUILD_DIR/OpenJPH"
fi
mkdir -p "$BUILD_DIR/simd" "$OUT_DIR"
(cd "$BUILD_DIR/simd" &&
  emcmake cmake "$WASM_DIR" -DCMAKE_BUILD_TYPE=Release -DOJPH_SRC="$BUILD_DIR/OpenJPH" >/dev/null &&
  emmake make -j8 decoder >/dev/null)
cp "$BUILD_DIR/simd/decoder.mjs" "$OUT_DIR/decoder-simd.mjs"
cp "$BUILD_DIR/simd/decoder.wasm" "$OUT_DIR/decoder-simd.wasm"
echo "built $OUT_DIR/decoder-simd.{mjs,wasm}"
