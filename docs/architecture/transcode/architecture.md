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
resolutions left out, for `clip-export`. `Htj2kEncoder` and `Htj2kDecoder`
hold no media timing: one frame in, one codestream out, and back.

### Full and proxy encoding
`EncodePipeline` turns a live run of frames into the full and proxy
codestreams an editor cuts on, for every publisher of uncompressed video:
- **Proxy**: The frame scaled down by 4 and encoded with a coarser step,
  rather than a resolution prefix of the full codestream. HTJ2K has no
  quality layers to drop, so a 480x270 prefix keeps the full quantization
  and costs about 35 Mbps, against about 3 Mbps for the scaled frame.
- **Workers**: A 1080p encode takes about 70 ms on one core, so three
  blocking threads, each with its own encoders, take the frames in turn, and
  the order of the workers that took one is how the results are read back.
  A frame whose worker is still busy is dropped rather than queued, so the
  delay stays bounded.
- **Groups**: Every frame decodes on its own, but a group starts only every
  second, since the media timeline gains a record per group. Both
  codestreams of a frame carry the same group start, so a publisher keys the
  proxy track on the same frames as the full one.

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
