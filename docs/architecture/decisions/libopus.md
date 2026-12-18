# `libopus` 1.5 for DRED in the Browser SDK (`wasm`)

**Status:** Accepted (2026-12-18)

## What

Add libopus 1.5.2 (BSD-3-Clause, https://opus-codec.org), the reference Opus codec, to `moq-wasm` as two WebAssembly modules built from source: `opus_dred_encoder.wasm` (1.5 MB, 1.1 MB gzip) and `opus_dred_decoder.wasm` (2.4 MB, 2.0 MB gzip). They encode and decode Opus with DRED (Deep REDundancy), which libopus 1.5 added: each packet carries a neural summary of the audio before it, so a receiver rebuilds frames lost in a burst from a packet that arrives after them. `sdk/js/opus/opus_dred.c` wraps the calls `src/media/internal/opusDred.ts` makes, and `sdk/js/opus/build.sh` (`npm run wasm:opus`) builds both modules (`emscripten.md`).

## Context

Audio sent in datagrams loses packets instead of waiting for retransmission. WebCodecs `AudioEncoder` and `AudioDecoder` offer Opus in-band FEC at best, which recovers one 20 ms frame, and no DRED. A PoC through a lossy UDP proxy found that DRED recovers bursts once the bitrate reaches 20–24 kbps, and that DRED together with in-band FEC needs about 48 kbps.

## Alternatives

- **WebCodecs Opus with in-band FEC**: no extra download, but recovers only the frame just before a packet, not a burst.
- **Linking libopus into the Rust `wasm` crate** (through `audiopus_sys` or `cc`): needs a C toolchain for wasm32 in every Rust wasm build, and every page would download the DNN weights, whether or not it uses DRED.
- **A prebuilt libopus wasm from npm** (such as `@evan/opus` or `opus-encdec`): none ships libopus 1.5 with DRED, and the SDK prefers to build the wasm it ships from source (`nnnoiseless.md`).
- **Building in every CI job and on every developer machine**: every job and developer that runs `npm run wasm` would need Docker and the 800 MB emscripten image, though the modules change only with libopus or `opus_dred.c`.

## Decision

Build libopus 1.5.2 with `OPUS_DRED` (which turns on the deep PLC that DRED decodes through), floating point, no intrinsics, and `-msimd128`. Link the encoder and the decoder calls into separate modules, so each carries only its own DNN weights: a page that only plays downloads the decoder, one that only publishes downloads the encoder. A worker fetches a module the first time a DRED track needs it, and the catalog marks DRED tracks so other tracks never do.

Commit both modules. `build.sh` downloads the release tarball from `downloads.xiph.org` and checks its SHA-256, and the `opus-wasm` job in `lint.yml` reruns it and fails when the result differs from the committed bytes, so the committed modules stay a build of the pinned sources. The build is reproducible: two builds on arm64 gave identical bytes.

## Consequences

- **Positive:** Bursts of lost audio are rebuilt from later packets. No CI job or developer needs emscripten unless they change the modules. The npm package ships the modules through Vite's asset handling, as with `noise_suppressor.wasm`.
- **Negative:** 3.9 MB of binaries in git history each time libopus or the glue changes. The encoder runs at complexity 10 in a worker (about 0.8 ms per 20 ms frame on an M1 Pro), and reading a packet's DRED takes about 0.6 ms.
- **Neutral:** The license is in `sdk/js/opus/COPYING`, which `scripts/third-party-notices.mjs` copies into `THIRD_PARTY_NOTICES.md`. Updating libopus means changing `OPUS_VERSION` and `OPUS_SHA256` in `build.sh`, running it, and committing the modules.

## Usage

- `wasm` (`moq-wasm`): `opusDred.ts`, loaded by the audio encoder and decoder workers for DRED tracks.
