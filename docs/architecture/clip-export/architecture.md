# `clip-export` Architecture

## Status
Living document. Update this file in the same change whenever the export
flow or the way a clip is played changes.

## Scope
`services/clip-export` cuts a highlight out of a camera that
`ingest-gateway` publishes from uncompressed RTP: it FETCHes a range of the
camera's HTJ2K `full` track from the relay, re-encodes it to H.264 with
`transcode` and publishes it once, live, as the MSF broadcast
`<camera namespace>/clips/<id>`, which `LivePlayer` plays. The editor
chooses the range on the camera's `proxy` track; both tracks share group and
object ids (see the `ingest-gateway` architecture document), so a location
picked on the proxy names the same frame on `full`.

## Flow
1. `POST /clips` takes the camera namespace and the first and last
   location, both included, and answers the clip's id and namespace at
   once; `GET /clips/<id>` reports `exporting`, `ready`, `playing`, `done`
   or `failed`.
2. A `ClipExportTask` opens its own client session and sends one standalone
   FETCH for the range (draft-ietf-moq-transport-14 §9.16). Each object goes
   through `mediapack::loc::Demuxer`, and the frames are fed to a
   `transcode::Transcoder` at the source size as they arrive, so the HTJ2K
   frames, about 5 Mbit each at 150 Mbps, are never all held at once; only the H.264
   output is kept.
3. Every HTJ2K frame is a keyframe, which would make every H.264 frame one
   too, so the export marks a keyframe every 2 seconds and the transcoder
   keys there.
4. The clip is played once, in real time. Its `BroadcastWriter` publishes
   the video on demand (`SourceTracks::demand_sender`): the catalog goes out
   at once, and the first frame waits until a viewer subscribes to the video,
   so a viewer that subscribes after reading the catalog still gets the
   clip from its first keyframe. A clip without a viewer for 10 minutes
   fails.

## Limits
A clip is played once and cannot be sought; MSF VOD publishing is not in
`broadcast`. The range must still be in the relay's cache, which is 60
seconds in memory, or up to an hour with `RELAY_DISK_CACHE_DIR`.
