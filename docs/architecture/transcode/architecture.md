# `transcode` Architecture

See [`crates/transcode/README.md`](../../../crates/transcode/README.md) for usage, supported codecs, and the GStreamer plugin packages each entry point needs.

## Modules

| Module | Responsibility |
| --- | --- |
| `transcoder` | Live H.264 adaptive-bitrate ladder with keyframe alignment (`draft-ietf-moq-cmsf-01` §3.2). |
| `compositor` | Offline multi-participant MP4 composition with active-speaker layout. |
| `pcm` | Blocking `decode_pcm` and `decode_audio` from an audio `EventSource`. |
| `frames` | Blocking `sample_frames` from a video `EventSource`. |
| `ladder` | Standard rendition ladder for `Transcoder`. |
| `pipeline` | Shared GStreamer pipeline, `appsrc`/`appsink`, and buffer helpers. |

## Keyframe Alignment

Renditions key only where the source does. The encoder's own keyframe interval
is pushed out of reach, and a key unit is requested for the frame that carries a
source keyframe's presentation time, so every rendition group starts on the same
presentation time as the source group (draft-ietf-moq-cmsf-01 §3.2).

The request is made from a probe on the encoder's sink pad as that frame
arrives, and asks for the next frame rather than for a running time.
GstVideoEncoder 1.24 matches requested running times against timestamps it has
already shifted by the encoder's `min_pts`, which x264enc sets to 1000 hours, so
a request for the source time is never honoured there.

## Blocking Decode Pipelines

`decode_pcm`, `Loudness::measure`, and `sample_frames` take an `EventSource`,
spawn a feeder thread that pushes samples into an
`appsrc ! decodebin3 ! ... ! appsink` pipeline, and pull decoded output on the
calling thread. They are called from `spawn_blocking` and use
`compositor::with_samples` to return an empty result without starting a pipeline
when the source has no samples. `decode_pcm` and `Loudness::measure` share
`pcm::decode_audio(events, format, rate, name, on_buffer)`, which runs
`appsrc ! decodebin3 ! audioconvert ! audioresample ! audio/x-raw` with mono
interleaved output at a fixed rate and calls `on_buffer` for each decoded
buffer. Decoder selection matches the compositor: `decodebin3` picks the decoder
for H.264, H.265, VP8, VP9, and AV1.

### Frame Sampling

`sample_frames(events, interval, max_side)` returns one `SampledFrame` for each
interval slot that has a frame, taking the first decoded frame at or after the
slot start (`first_pts + k * interval`); slots with no frames get no frame, and
none is taken after the first 2,160 of a source. A
pad probe on an `identity` gate after `decodebin3` drops frames between slots
before `videoconvert` and the `tee`, so only selected frames reach the two
branches: `videoscale ! videoconvert ! video/x-raw,format=RGBx ! videoconvert !
video/x-raw,format=I420,colorimetry=1:4:0:0 ! jpegenc` for a full-range JPEG
(quality 85, longer side at most `max_side`, aspect kept) and `videoscale !
videoconvert` for a 64×36 `GRAY8`
luma thumbnail. `SlotSelector` drives the streaming selection; the pure
`select_slot_frames` function exposes the same slot logic to the property test.
