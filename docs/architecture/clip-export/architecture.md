# `clip-export` Architecture

## Status
Living document. Update this file in the same change whenever the export
flow or the way a clip is played changes.

## Scope
`services/clip-export` composites a highlight out of cameras that
`ingest-gateway` publishes from uncompressed RTP: segments of the cameras'
HTJ2K `full` tracks, each with its speed, zoom and transition, under
graphics the editor drew. It FETCHes the segments from the relay, decodes
them with `transcode::htj2k`, composites 1920x1080 frames, encodes them to H.264 with
`transcode` and publishes the result once, live, as the MSF broadcast
`<--namespace>/<id>`, which `LivePlayer` plays. The editor picks the
segments on the cameras' `proxy` tracks; both tracks share group and object
ids (see the `ingest-gateway` architecture document), so a location picked on
the proxy names the same frame on `full`.

The clip is played on the relay the segments are FETCHed from, or on
`--publish-url`. With an on-site relay holding the `full` tracks and a cloud
relay the editor reads, which `uplink` feeds with the proxies (see the
`uplink` architecture document), `clip-export` runs on site: the `full`
frames stay on the site's network and only the H.264 clip goes to the cloud.

## Flow
1. `POST /clips` takes a `Program` (`program.rs`) and answers the clip's id
   and namespace at once; `GET /clips/<id>` reports `exporting`, `ready`,
   `playing`, `done` or `failed`. A program carries its graphics as
   straight-alpha RGBA in Base64, so the body may be up to 32 MB, past
   `http_server`'s JSON limit.
2. A `ClipExportTask` opens its own client session and sends one standalone
   FETCH per segment (draft-ietf-moq-transport-14 §9.16), keeping the
   codestreams, about 5 Mbit a frame at 150 Mbps, rather than decoded frames:
   every segment's length must be known before rendering, since a
   transition is bounded by both segments it joins.
3. `render` walks the output frames in order. A segment at speed `s` lasts
   `frames / s` output frames, each showing the source frame at its
   position times `s`, so slow motion repeats frames. Its zoom moves the
   source crop linearly from `from` at its first frame to `to` at its last,
   scaled to the output with bilinear filtering per plane. A crossfade of
   `n` frames overlaps the segments: the last `n` pictures of the leaving one
   are held and blended into the first `n` of the entering one. A flash of
   `n` frames fades the last `n / 2` to white and the first `n / 2` back,
   without overlap. The graphics are drawn last, over every frame. Source
   frames are decoded a batch of 12 at a time on 6 threads, so a frame
   repeated in slow motion is decoded once.
4. The frames go to `Transcoder::from_raw`, keyed every 2 seconds of the
   output; the renderer runs on a blocking thread because the transcoder's
   input blocks while its pipeline is full.
5. The clip is played once, in real time. Its `BroadcastWriter` publishes
   the video on demand (`SourceTracks::demand_sender`): the catalog goes out
   at once, and the first frame waits until a viewer subscribes to the video,
   so a viewer that subscribes after reading the catalog still gets the
   clip from its first keyframe. A clip without a viewer for 10 minutes
   fails.

The encoded clip is kept in memory, so `POST /clips/<id>/play` plays a clip
that is done or failed again under the same namespace, its group ids taken
anew from the wall clock.

## Export requests over MoQT
An editor on a cloud relay cannot reach the HTTP API of a `clip-export` on
site, behind NAT. With `--request-namespace`, `clip-export` also takes
requests over MoQT on the relay the clips are played on, dialing out to it:

1. It SUBSCRIBE_NAMESPACEs the prefix for namespaces and tracks
   (`client::Session::watch_tracks`) and accepts each editor's PUBLISH of
   `<prefix>/<editor>`/`requests`, from the start of its current group;
   other tracks are refused.
2. Each object of `requests` is one JSON request: `export` with a `job` and
   a `Program`, or `replay` with a `job`. The job names the clip, which is
   played as `<--namespace>/<job>`, so it has no `/`.
3. `clip-export` PUBLISHes `<prefix>/<editor>`/`status` and writes each state
   of the editor's clips there as a group of its own: the `GET /clips/<id>`
   body with the `job` and the clip's `namespace`. The editor reads it from
   the start of its current group.

A job already taken is reported but not exported again, so an editor may
publish a request again, and the relay hands an editor's request over again
when `clip-export` subscribes anew. `ClipRegistry` keeps each clip's state in
a `watch` channel, which both the HTTP API and the status reports read; HTTP
clips are numbered past the jobs taken.

## Limits
A clip is played live and cannot be sought; MSF VOD publishing is not in
`broadcast`. A segment must still be in the relay's cache, which is 60
seconds in memory, or up to an hour with `RELAY_DISK_CACHE_DIR`. All of a
program's codestreams are held in memory while it renders.
