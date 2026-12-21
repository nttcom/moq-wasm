# GStreamer for Media Pipelines

**Status:** Accepted (2026-09-08)

## What

Packages that decode, encode, or receive media through native codecs and protocol plugins use the GStreamer Rust bindings `gstreamer` and `gstreamer-app` 0.25. Each package runs a pipeline description with `appsrc` and `appsink` at the Rust boundary, except `gst-plugin-moqt`, which is itself a GStreamer element.

GStreamer stays confined to `transcode`, `ingest-gateway`, `live-translate`, `sip-gateway`, and `gst-plugin-moqt`. `moqt`, `mediapack`, and `broadcast` compile without it.

## Context

`mediapack` stays codec-free on purpose: it has pure-Rust containers and bitstream syntax only. Transcoding, Opus and G.711 conversion, RTSP input, and a sink element for `gst-launch-1.0` need native codecs and protocol plugins, which GStreamer already has. CI installs `gstreamer1.0-plugins-base`, which provides `opusdec`, `opusenc`, `audioconvert`, and `audioresample`.

## Alternatives

- **`ffmpeg-next`:** Decode, scale, and N encode pipelines (or a `libavfilter` graph) must be driven by hand, with per-platform glue for hardware encoders. `ingest-gateway pull` used it until 2026-10-09.
- **Pure-Rust or lightweight codecs:** `openh264` encodes only baseline H.264 through C bindings, `rav1e` is too slow for real time, and neither has hardware acceleration. Pure-Rust Opus decoders exist, but no maintained pure-Rust Opus encoder does.
- **Codec crates per format:** `opus` (`libopus` bindings) with the `rubato` resampler, or `audiopus` with hand-written G.711 tables and a resampler. Lighter at run time, but two or three new pieces, one of them a new C binding, for what GStreamer already does.
- **External `ffmpeg` or `gst-launch` processes that feed SRT streams:** No Rust dependency, but adds process management and one more SRT hop per rendition.

## Decision

Use the GStreamer Rust bindings, and keep them out of the shared protocol and media crates. A package opts in by depending on them.

## Usage

### `transcode`

Since 2026-09-08. Decodes incoming H.264 access units and re-encodes them in-process into several resolutions and bitrates, behind a `MediaEvent`-in, `MediaEvent`-out boundary. `ingest-gateway` publishes the source rendition as received, and viewers on constrained links need lower-bitrate renditions.

`tee` fans out to N `videoscale ! x264enc` branches with native back-pressure. Replacing `x264enc` with `vtenc_h264` or `nvh264enc` changes only the pipeline description. `mediapack` and the bridges compile without GStreamer unless they opt in to `transcode`.

The crate also runs offline compositing, PCM decoding, and video frame sampling (`sample_frames`) through GStreamer pipelines. `sample_frames` needs `jpegenc` from `gst-plugins-good` in addition to the base plugins the compositor uses.

### `gst-plugin-moqt`

Since 2026-09-18. A `cdylib` GStreamer plugin with the `moqtsink` element. Operators who repackage SRT, RTMP, or file inputs into MoQT define pipelines in `gst-launch-1.0` (for example `srtsrc ! tsdemux ! h264parse`) and let GStreamer demux and parse. `broadcast` already implements the MoQT session, MSF catalog, LOC and CMAF objects, and FETCH cache. The element converts GStreamer buffers into `mediapack::MediaEvent`s.

`moqtsink` subclasses `gst::Element` directly with two request sink pads (`video` and `audio`), so one element owns one MoQT session and demuxer pads link by caps. `gst::plugin_define!` declares the plugin descriptor from Cargo package metadata, without a build script or `gst-plugin-version-helper`.

Alternatives rejected for this package:

- **More input protocols in `ingest-gateway`:** Needs a Rust listener and demuxer per protocol, while GStreamer already supports them, with filters, encoders, and format conversion.
- **A standalone `appsink` binary (`gstreamer-app`):** Fixes the pipeline in Rust, and cannot be composed inside `gst-launch-1.0` or other GStreamer hosts.
- **A `gst_base::BaseSink` subclass:** Exposes one fixed sink pad, so audio and video would need two elements that share one MoQT session out of band.

### `live-translate`

Since 2026-10-06. The translator bridges Opus on MoQT and raw PCM on the Gemini Live API in both directions.

- **Input pipeline:** Decodes incoming Opus packets and resamples them from 48 kHz to 16 kHz mono PCM for Gemini.
- **Output pipeline:** Encodes the 24 kHz mono PCM from Gemini into 20 ms Opus packets for the translated MoQT tracks.

Decoding, downmixing, and resampling are one pipeline string. Encoded packet timestamps are stamped in push order instead of read from GStreamer, because GStreamer re-times buffers across the timestamp jumps that silence causes.

### `ingest-gateway`

Since 2026-10-09. `gstreamer` and `gstreamer-app` replaced `ffmpeg-next` in `ingest-gateway pull`. A pipeline of `rtspsrc`, RTP depayloaders, `h264parse`, and `appsink` receives the RTSP stream of the camera and delivers H.264 access units and audio frames to the bridge.

IP cameras place H.264 parameter sets differently: in band before every IDR, out of band in SDP `sprop-parameter-sets`, or both. The FFmpeg input passed Annex-B packets through unchanged and attached its own `avcC` as the LOC Video Config extension. On cameras that send in-band SPS and PPS (such as Tapo C2xx), browser WebCodecs decoders failed on every keyframe, because a `description` makes the decoder expect length prefixes (`draft-ietf-moq-loc-04` §2.1). Dropping the extension without injecting the SDP parameter sets breaks late joiners on SDP-only cameras. Every other LOC publisher in this workspace (browser, `ingest-gateway`, and `gst-plugin-moqt`) sends Annex-B with in-band parameter sets and no Video Config.

- `h264parse config-interval=-1` injects SPS and PPS, including those from SDP, before every IDR. The output is byte-stream Annex-B with no `avcC`, so late joiners can decode every group.
- `rtspsrc` handles RTSP over TCP, authentication, and the RTP jitter buffer.
- The bridge still runs `ParameterSetTracker` on access units to derive the codec string.

Alternatives rejected for this package:

- **Keep FFmpeg, drop Video Config in Annex-B mode, and seed `mediapack::h264::ParameterSetTracker` from SDP extradata:** A smaller diff, but needs a new seeding entry point, and FFmpeg delivers extradata in Annex-B, not in the `avcC` format that the old code parsed.
- **Keep FFmpeg, and convert Annex-B to length prefixes in the player when `description` is present:** Valid per LOC, but fixes only this player and leaves `ingest-gateway pull` inconsistent with every other publisher.

### `sip-gateway`

Since 2026-11-20. `media/transcoder.rs` runs two pipelines from `appsrc` to `appsink` per call.

- **Trunk to MoQT:** G.711 (8 kHz) to 20 ms Opus (48 kHz) through `mulawdec` or `alawdec ! audioresample ! opusenc`.
- **MoQT to trunk:** Opus (48 kHz) to G.711 (8 kHz) through `opusdec ! audioresample ! mulawenc` or `alawenc`.

Browser clients publish and play 48 kHz Opus, and SIP trunks send and expect 8 kHz G.711, so every call transcodes both directions and resamples by a factor of 6. Publishing G.711 directly onto MoQT would remove one direction, but every subscriber (browsers, `recorder`, and `live-translate`) would need a second codec, and PCMU is unsupported there.

## Consequences

- `ingest-gateway pull` needs the GStreamer runtime with `gst-plugins-good` (`rtspsrc` and the RTP depayloaders) and `gst-plugins-bad` (`h264parse`). `ffmpeg-next` left the workspace, and CI no longer installs FFmpeg dev packages or `libclang`.
- When a camera also sends in-band SPS and PPS, `ingest-gateway pull` keyframes carry the parameter sets twice: the copy from `h264parse`, then the camera's own. H.264 allows repeated parameter sets, and decoders handle them.
- `live-translate` container images need the GStreamer runtime and base plugins, so they cannot use the distroless base image that other services use.
- `opusenc` holds back the last frame until the next frame arrives. The final 20 ms of each translated utterance in `live-translate` publishes late, and viewers usually drop it.
