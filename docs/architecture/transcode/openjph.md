# OpenJPH for HTJ2K encoding

## Status

Accepted

## Date

2026-11-20

## What

Link `transcode`, behind a new `htj2k` feature, against the system OpenJPH
library (0.33 or later), through a C shim over its C++ API, to encode
uncompressed frames into HTJ2K (ISO/IEC 15444-15) codestreams.

## Context

The ingest-gateway bridge takes uncompressed video (RFC 4175, the payload of
SMPTE ST 2110-20) and publishes it as an all-intra mezzanine track and a
low-resolution proxy track for browser-based editing. Both need an HTJ2K
encoder fast enough for 1080p30 on a CPU: a benchmark on an M1 Pro, with
OpenJPH's own tools and a browser page built for it, measured about 55 ms per
1080p frame on one thread at 3.2 bits per pixel, and the browser build
decoding one in about 25 ms in one Worker with WASM SIMD. No encoder for
JPEG 2000 Part 15 is written in Rust.

## Alternatives

- OpenJPEG, through GStreamer or FFmpeg. It decodes HTJ2K but encodes only
  Part 1 JPEG 2000, whose block coder is several times slower.
- Kakadu. Fast and complete, but proprietary and licensed per deployment.
- Grok. A fork of OpenJPEG with an HTJ2K encoder, licensed AGPL.
- Building OpenJPH from source in `build.rs` with the `cmake` crate. It frees
  each machine from installing OpenJPH, at the cost of a C++ build in every
  clean build of the crate.

## Decision

Use the system OpenJPH (BSD-2-Clause), found with pkg-config. It is the
reference HTJ2K implementation of the standard's editor, the encoder the
benchmark measured, and its browser build is the decoder the editor will use,
so both ends share one implementation. Only `transcode` with its `htj2k`
feature links it, and `ingest-gateway` enables that feature only through its own
`htj2k` feature, so a `ingest-gateway` build without that feature, such as its
container image, does not need OpenJPH. The codec sits in `transcode`, beside
the GStreamer one, rather than in a crate of its own: both run a native codec
over `mediapack`'s types, and `mediapack` stays pure Rust.

## Consequences

### Positive

- Encoding speed matches the benchmark.
- `ingest-gateway` builds without OpenJPH unless its `htj2k` feature is on.

### Negative

- A build that enables the `htj2k` feature, including a workspace build once
  a member enables it, needs OpenJPH 0.33 or later installed with its
  pkg-config file, as `transcode` already needs GStreamer.
- The C++ API is wrapped by hand, with `unsafe` at the FFI boundary.
