#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/mobile-android}"

API_LEVEL=29
JNI_LIBS_DIR="$ROOT/sdk/kotlin/moqwasm/src/main/jniLibs"
GENERATED_KOTLIN_DIR="$ROOT/sdk/kotlin/moqwasm/src/main/generated"

if [[ -n "${ANDROID_NDK_HOME:-}" ]]; then
    NDK="$ANDROID_NDK_HOME"
else
    if [[ -z "${ANDROID_HOME:-}" || ! -d "$ANDROID_HOME/ndk" ]]; then
        echo "error: set ANDROID_NDK_HOME, or ANDROID_HOME to an SDK with an ndk/ directory" >&2
        exit 1
    fi
    NDK="$ANDROID_HOME/ndk/$(ls -1 "$ANDROID_HOME/ndk" | sort -V | tail -n 1)"
fi
if [[ ! -d "$NDK" ]]; then
    echo "error: NDK directory not found: $NDK" >&2
    exit 1
fi

case "$(uname -s)" in
    Darwin) HOST_TAG=darwin-x86_64 ;;
    Linux) HOST_TAG=linux-x86_64 ;;
    *)
        echo "error: unsupported host $(uname -s)" >&2
        exit 1
        ;;
esac
TOOLCHAIN="$NDK/toolchains/llvm/prebuilt/$HOST_TAG"
if [[ ! -d "$TOOLCHAIN" ]]; then
    echo "error: NDK toolchain not found: $TOOLCHAIN" >&2
    exit 1
fi
READELF="$TOOLCHAIN/bin/llvm-readelf"
AR="$TOOLCHAIN/bin/llvm-ar"

TARGETS=(
    aarch64-linux-android
    armv7-linux-androideabi
    x86_64-linux-android
)
ABIS=(
    arm64-v8a
    armeabi-v7a
    x86_64
)
LINKERS=(
    "$TOOLCHAIN/bin/aarch64-linux-android$API_LEVEL-clang"
    "$TOOLCHAIN/bin/armv7a-linux-androideabi$API_LEVEL-clang"
    "$TOOLCHAIN/bin/x86_64-linux-android$API_LEVEL-clang"
)

for target in "${TARGETS[@]}"; do
    if ! rustup target list --installed | grep -qx "$target"; then
        echo "error: Rust target $target is not installed; run: rustup target add $target" >&2
        exit 1
    fi
done

export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="${LINKERS[0]}"
export CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER="${LINKERS[1]}"
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="${LINKERS[2]}"
export CC_aarch64_linux_android="${LINKERS[0]}"
export CC_armv7_linux_androideabi="${LINKERS[1]}"
export CC_x86_64_linux_android="${LINKERS[2]}"
export AR_aarch64_linux_android="$AR"
export AR_armv7_linux_androideabi="$AR"
export AR_x86_64_linux_android="$AR"
for linker in "${LINKERS[@]}"; do
    if [[ ! -x "$linker" ]]; then
        echo "error: NDK linker not found: $linker" >&2
        exit 1
    fi
done

cargo build --profile mobile -p mobile \
    --target aarch64-linux-android \
    --target armv7-linux-androideabi \
    --target x86_64-linux-android

rm -rf "$JNI_LIBS_DIR" "$GENERATED_KOTLIN_DIR"
mkdir -p "$GENERATED_KOTLIN_DIR"
for index in "${!TARGETS[@]}"; do
    target="${TARGETS[$index]}"
    abi="${ABIS[$index]}"
    mkdir -p "$JNI_LIBS_DIR/$abi"
    cp "$CARGO_TARGET_DIR/$target/mobile/libmoq_wasm_mobile.so" \
        "$JNI_LIBS_DIR/$abi/libmoq_wasm_mobile.so"
done

# Google Play requires 16 KB page alignment on 64-bit ABIs.
for abi in arm64-v8a x86_64; do
    so="$JNI_LIBS_DIR/$abi/libmoq_wasm_mobile.so"
    while read -r alignment; do
        if (( alignment < 0x4000 )); then
            echo "error: $abi has a LOAD segment with alignment $alignment (< 0x4000)" >&2
            exit 1
        fi
    done < <("$READELF" -lW "$so" | awk '$1 == "LOAD" { print $NF }')
done

cargo run -p mobile --features bindgen --bin uniffi-bindgen -- generate \
    --library "$CARGO_TARGET_DIR/x86_64-linux-android/mobile/libmoq_wasm_mobile.a" \
    --language kotlin \
    --out-dir "$GENERATED_KOTLIN_DIR"
