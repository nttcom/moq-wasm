# `transcode` Architecture

## Status
Living document. Update this file in the same change whenever the HTJ2K
codec's boundary or the codestream it writes changes.

## Scope
`crates/transcode` re-encodes `mediapack` media events with GStreamer
(see [gstreamer.md](gstreamer.md)) behind the default `gstreamer` feature.
Its `htj2k` module, behind the feature of the same name, links the system
OpenJPH (see [openjph.md](openjph.md)). Each feature links only its own
library, so a build with `default-features = false` and `htj2k` needs
OpenJPH and not GStreamer.

## HTJ2K
`transcode::htj2k` encodes planar 8-bit YCbCr 4:2:2 frames
(`mediapack::raw_video::RawVideoFrame`) into HTJ2K codestreams for
`ingest-gateway`, and decodes them back, at full size or with finer
resolutions left out, for `clip-export`. It holds no media timing or track
logic: one frame in, one codestream out, and back.

### Encoder and decoder boundary
`Htj2kEncoder` and `Htj2kDecoder` each own one OpenJPH codec behind the C
shims in `shim/htj2k/`, which
catches OpenJPH's C++ exceptions and returns their message, so no exception
crosses into Rust. Both are `Send` but not `Sync`: a caller that
codes frames in parallel runs one per thread. Each call builds a
new OpenJPH codestream and returns a copy of its bytes, so a codestream
never refers to the encoder's buffer after the call.

### Codestream layout
Every codestream has one tile, RPCL progression, 64x64 code blocks, the
irreversible 9/7 wavelet with the configured quantization step, no colour
transform (the samples are already YCbCr), one tile-part per resolution and
a TLM marker. A tile-part per resolution makes the first `k` tile-parts a
codestream of the `k`-th resolution, which a decoder reads by skipping the
levels above it.
