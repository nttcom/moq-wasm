# `transcode` Architecture

See [`crates/transcode/README.md`](../../../crates/transcode/README.md) for usage, supported codecs, and the GStreamer plugin packages each entry point needs.

## Modules

| Module | Responsibility |
| --- | --- |
| `transcoder` | Live H.264 adaptive-bitrate ladder with keyframe alignment (`draft-ietf-moq-cmsf-01` §3.2). |
| `compositor` | Offline multi-participant MP4 composition with active-speaker layout. |
| `pcm` | Blocking `decode_pcm` from an audio `EventSource`. |
| `frames` | Blocking `sample_frames` from a video `EventSource`. |
| `ladder` | Standard rendition ladder for `Transcoder`. |
| `pipeline` | Shared GStreamer pipeline, `appsrc`/`appsink`, and buffer helpers. |

## Blocking Decode Pipelines

`decode_pcm` and `sample_frames` take an `EventSource`, run a blocking
`appsrc ! decodebin3 ! ... ! appsink` pipeline on the calling thread, and are
called from `spawn_blocking`. Both use `compositor::with_samples` to return an
empty result without starting a pipeline when the source has no samples.
Decoder selection matches the compositor: `decodebin3` picks the decoder for
H.264, H.265, VP8, VP9, and AV1.

### Frame Sampling

`sample_frames(events, interval, max_side)` returns one `SampledFrame` per
interval slot, taking the first decoded frame at or after the slot start
(`first_pts + k * interval`). A pad probe on the decoded raw video drops frames
between slots before the `tee`, so only selected frames reach the two branches:
`videoscale ! jpegenc` for a JPEG (quality 85, longer side at most `max_side`,
aspect kept) and `videoscale ! videoconvert` for a 64×36 `GRAY8` luma
thumbnail. `SlotSelector` drives the streaming selection; the pure
`select_slot_frames` function exposes the same slot logic to the property test.
