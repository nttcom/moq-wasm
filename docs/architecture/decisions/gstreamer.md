# GStreamer for Media Pipelines

**Status:** Accepted (2026-09-08)

## What

Packages that decode, encode, or receive media through native codecs and protocol plugins use the GStreamer Rust bindings `gstreamer` and `gstreamer-app` 0.25. Each package runs a pipeline description with `appsrc` and `appsink` at the Rust boundary, except `gst-plugin-moqt`, which is itself a GStreamer element.

GStreamer stays confined to `transcode`, `ingest-gateway`, `live-translate`, `sip-gateway`, and `gst-plugin-moqt`. `moqt`, `mediapack`, and `broadcast` compile without it.

## Context

`mediapack` stays codec-free on purpose: it has pure-Rust containers and bitstream syntax only. Transcoding, Opus and G.711 conversion, RTSP input, and a sink element for `gst-launch-1.0` need native codecs and protocol plugins, which GStreamer already has. CI installs `gstreamer1.0-plugins-base`, which provides `opusdec`, `opusenc`, `audioconvert`, and `audioresample`.

## Alternatives

- **`ffmpeg-next`:** Decode, scale, and N encode pipelines (or a `libavfilter` graph) must be driven by hand, with per-platform glue for hardware encoders.
- **Pure-Rust or lightweight codecs:** `openh264` encodes only baseline H.264 through C bindings, `rav1e` is too slow for real time, and neither has hardware acceleration. Pure-Rust Opus decoders exist, but no maintained pure-Rust Opus encoder does.
- **Codec crates per format:** `opus` (`libopus` bindings) with the `rubato` resampler, or `audiopus` with hand-written G.711 tables and a resampler. Lighter at run time, but two or three new pieces, one of them a new C binding, for what GStreamer already does.
- **External `ffmpeg` or `gst-launch` processes that feed SRT streams:** No Rust dependency, but adds process management and one more SRT hop per rendition.

## Decision

Use the GStreamer Rust bindings, and keep them out of the shared protocol and media crates. A package opts in by depending on them.

## Usage

### `transcode`

Re-encodes H.264 in-process into several renditions, behind a `MediaEvent`-in, `MediaEvent`-out boundary. Replacing `x264enc` with `vtenc_h264` or `nvh264enc` changes only the pipeline description. `sample_frames` also needs `jpegenc` from `gst-plugins-good`.

### `gst-plugin-moqt`

A `cdylib` plugin with the `moqtsink` element, so that operators can publish SRT, RTMP, or file inputs from a `gst-launch-1.0` pipeline. `moqtsink` subclasses `gst::Element` directly with two request sink pads (`video` and `audio`), so one element owns one MoQT session and demuxer pads link by caps.

Alternatives rejected for this package:

- **More input protocols in `ingest-gateway`:** Needs a Rust listener and demuxer per protocol, while GStreamer already supports them, with filters, encoders, and format conversion.
- **A standalone `appsink` binary (`gstreamer-app`):** Fixes the pipeline in Rust, and cannot be composed inside `gst-launch-1.0` or other GStreamer hosts.
- **A `gst_base::BaseSink` subclass:** Exposes one fixed sink pad, so audio and video would need two elements that share one MoQT session out of band.

### `live-translate`

Converts between 48 kHz Opus on MoQT and the raw PCM of the Gemini Live API. Encoded packet timestamps are stamped in push order instead of read from GStreamer, because GStreamer re-times buffers across the timestamp jumps that silence causes.

### `ingest-gateway`

Receives RTSP for `ingest-gateway pull`. `h264parse config-interval=-1` must stay: it injects SPS and PPS, including those from SDP, before every IDR. The output is byte-stream Annex-B with no `avcC`, like every other LOC publisher in this workspace.

- Without the injected parameter sets, late joiners fail on cameras that send them only in SDP `sprop-parameter-sets`.
- With an `avcC` as the LOC Video Config extension, browser WebCodecs decoders fail on every keyframe of cameras that send in-band SPS and PPS (such as Tapo C2xx), because a `description` makes the decoder expect length prefixes (`draft-ietf-moq-loc-04` §2.1).

Alternatives rejected for this package:

- **FFmpeg without Video Config, seeding `mediapack::h264::ParameterSetTracker` from SDP extradata:** Needs a new seeding entry point, and FFmpeg delivers extradata in Annex-B, not in `avcC` format.
- **FFmpeg, and convert Annex-B to length prefixes in the player when `description` is present:** Valid per LOC, but fixes only this player and leaves `ingest-gateway pull` inconsistent with every other publisher.

### `sip-gateway`

Transcodes every call in both directions between 8 kHz G.711 on the SIP trunk and 48 kHz Opus on MoQT. Publishing G.711 directly onto MoQT would remove one direction, but every subscriber (browsers, `recorder`, and `live-translate`) would need a second codec, and PCMU is unsupported there.

## Consequences

- `ingest-gateway pull` needs the GStreamer runtime with `gst-plugins-good` (`rtspsrc` and the RTP depayloaders) and `gst-plugins-bad` (`h264parse`).
- When a camera also sends in-band SPS and PPS, `ingest-gateway pull` keyframes carry the parameter sets twice: the copy from `h264parse`, then the camera's own. H.264 allows repeated parameter sets, and decoders handle them.
- `live-translate` container images need the GStreamer runtime and base plugins, so they cannot use the distroless base image that other services use.
- `opusenc` holds back the last frame until the next frame arrives. The final 20 ms of each translated utterance in `live-translate` publishes late, and viewers usually drop it.
