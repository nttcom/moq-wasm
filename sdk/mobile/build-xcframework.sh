#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/mobile-ios}"
# The SDK supports iOS 16+. Without this, the C compiler in aws-lc-sys picks
# the Xcode SDK's default deployment target (newer than the Rust linker's).
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-16.0}"

DEVICE_TARGET=aarch64-apple-ios
SIMULATOR_TARGET=aarch64-apple-ios-sim
BUILD_DIR="$ROOT/sdk/swift/build"
BINDINGS_DIR="$BUILD_DIR/bindings"
HEADERS_DIR="$BUILD_DIR/headers"
MODULE=moq_wasm_mobileFFI
GENERATED_SWIFT_DIR="$ROOT/sdk/swift/Sources/MoqWasm/Generated"
XCFRAMEWORK="$BUILD_DIR/MoqWasmFFI.xcframework"

for target in "$DEVICE_TARGET" "$SIMULATOR_TARGET"; do
    if ! rustup target list --installed | grep -qx "$target"; then
        echo "error: Rust target $target is not installed; run: rustup target add $target" >&2
        exit 1
    fi
done

cargo build --profile mobile -p mobile \
    --target "$DEVICE_TARGET" --target "$SIMULATOR_TARGET"

rm -rf "$BINDINGS_DIR" "$HEADERS_DIR" "$GENERATED_SWIFT_DIR" "$XCFRAMEWORK"
mkdir -p "$BINDINGS_DIR" "$HEADERS_DIR/$MODULE" "$GENERATED_SWIFT_DIR"

cargo run -p mobile --features bindgen --bin uniffi-bindgen -- generate \
    --library "$CARGO_TARGET_DIR/$SIMULATOR_TARGET/mobile/libmoq_wasm_mobile.a" \
    --language swift \
    --out-dir "$BINDINGS_DIR"

cp "$BINDINGS_DIR"/*.swift "$GENERATED_SWIFT_DIR/"
# SwiftPM binary targets discover the Clang module only through module.modulemap.
# Xcode copies the headers of every XCFramework of an app into one directory, so
# the file needs a directory of its own.
cp "$BINDINGS_DIR/$MODULE.h" "$HEADERS_DIR/$MODULE/"
cp "$BINDINGS_DIR/$MODULE.modulemap" "$HEADERS_DIR/$MODULE/module.modulemap"

xcodebuild -create-xcframework \
    -library "$CARGO_TARGET_DIR/$DEVICE_TARGET/mobile/libmoq_wasm_mobile.a" -headers "$HEADERS_DIR" \
    -library "$CARGO_TARGET_DIR/$SIMULATOR_TARGET/mobile/libmoq_wasm_mobile.a" -headers "$HEADERS_DIR" \
    -output "$XCFRAMEWORK"
