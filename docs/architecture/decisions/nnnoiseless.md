# `nnnoiseless` for Noise Suppression in the Browser SDK (`noise-suppressor`)

**Status:** Accepted (2026-11-30)

## What

Add `nnnoiseless` (BSD-3-Clause), a Rust port of RNNoise (https://github.com/xiph/rnnoise), as the only dependency of `crates/noise-suppressor`. The crate's `NoiseSuppressor` denoises one channel of 48 kHz PCM in chunks of any length, for the SDKs and gateways that publish PCM they hold. On wasm32 it also builds to `noise_suppressor.wasm` (about 400 KB), which `rnnoise`, the built-in `AudioProcessor` of `moq-wasm/media`, runs in an `AudioWorklet`, one wasm instance per channel.

## Context

Pages publishing a microphone asked for noise suppression beyond the browser's `noiseSuppression` constraint, with a way to switch to another library. The SDK takes any `AudioProcessor` (`MediaStreamTrack` in, processed track out) and needs one implementation that runs on every supported browser without extra page setup.

## Alternatives

- **VoxLock** (Apache-2.0 code and weights, onnxruntime-web MIT): removes other voices as well as noise, but needs a 47 MB model and 14 MB of onnxruntime wasm. In Chromium on an M1 Pro, one second of audio took about 2 s on one WASM thread and 0.65 s on four, which need a cross-origin isolated page (COOP/COEP) and use about three cores.
- **`@sapphi-red/web-noise-suppressor`** (MIT): an RNNoise `AudioWorklet` ready to use, but it ships a prebuilt RNNoise wasm and loader from another package (`@shiguredo/rnnoise-wasm`); the SDK prefers to build the wasm it ships from source.
- **`@shiguredo/noise-suppression`**: also a prebuilt wasm, and it reads tracks with `MediaStreamTrackProcessor`, which Safari lacks.
- **Building xiph's C RNNoise with emscripten**: the same algorithm, but adds an emscripten toolchain to CI; `nnnoiseless` builds with the Rust toolchain the SDK already uses.
- **The browser's `noiseSuppression` constraint only**: already available through `MediaTrackConstraints`; its strength varies by browser and cannot be switched.

## Decision

Use `nnnoiseless` without default features (which only add its command-line tool). `NoiseSuppressor` does the framing into RNNoise's 10 ms frames for every caller. The wasm exports only `samples` and `process`, without wasm-bindgen, so the worklet instantiates it from bytes with no imports; wasm-bindgen's glue needs `TextDecoder` and `fetch`, which an `AudioWorkletGlobalScope` lacks.

## Consequences

- **Positive:** Pages switch noise suppression on, off or to another library during a call; pages that do not call `rnnoise` download none of it. A 10 ms frame takes about 0.1 ms (1% of a core).
- **Negative:** The worklet runs a 48 kHz `AudioContext`, so the browser resamples other microphone rates, and the output is a frame (10 ms) behind the input. RNNoise removes steady noise, not other voices.
- **Neutral:** The licenses of the crates in `noise_suppressor.wasm` are in `sdk/js/js/THIRD_PARTY_NOTICES.md`, which `npm run build` generates and the tarball includes.
