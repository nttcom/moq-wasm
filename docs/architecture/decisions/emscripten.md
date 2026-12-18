# Emscripten for C Libraries in the Browser SDK (`wasm`)

**Status:** Accepted (2026-12-18)

## What

Use Emscripten 7.0.5 (MIT and University of Illinois/NCSA), the C/C++ to WebAssembly toolchain, to build the libopus modules of `moq-wasm` (`libopus.md`). `sdk/js/opus/build.sh` runs it in the official `emscripten/emsdk` Docker image, pinned by digest.

## Context

libopus is C with a CMake build. The SDK's other wasm comes from Rust, and no Rust toolchain builds C sources and their libc for the browser on its own.

## Alternatives

- **Plain clang with `--target=wasm32` and wasi-libc**: no Emscripten, but needs a pinned wasi-sdk and hand-written CMake toolchain settings for libopus; Emscripten ships both, and libopus builds with `emcmake` unchanged.
- **Installing emsdk on the CI runner or the developer's machine**: `emsdk install` fetches the toolchain from Google Cloud Storage with no checksum the build can pin; an image pinned by digest is checksum-verified by Docker.

## Decision

Build in `emscripten/emsdk:7.0.5@sha256:b65cf3fb…` as the calling user, with the Emscripten cache in the container's `/tmp`. Link `-sSTANDALONE_WASM --no-entry`, with no Emscripten JavaScript glue: the modules import only three WASI stubs and a memory growth notice, which `opusDred.ts` supplies, so a worker instantiates them from bytes without bundler support for Emscripten's loader.

## Consequences

- **Positive:** One command with only curl and Docker rebuilds the modules, on a developer machine or in CI, byte for byte.
- **Negative:** The `opus-wasm` CI job pulls an 800 MB image when the modules or their build change.
- **Neutral:** A newer Emscripten changes the bytes; bumping the image digest means rebuilding and committing the modules in the same change.

## Usage

- `wasm` (`moq-wasm`): `sdk/js/opus/build.sh`.
