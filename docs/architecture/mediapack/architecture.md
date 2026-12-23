# `mediapack` Architecture

See [`crates/mediapack/README.md`](../../../crates/mediapack/README.md) for supported formats, the `MediaEvent` model, and module layout.

## RTP Stream Alignment by Sender Reports

`rtp::Demuxer` turns RTP datagrams into `MediaEvent`s with presentation times
relative to a session timeline. Each stream (SDP payload type) keeps its SSRC
and its own state:

- **Mapping**: an RTCP sender report (RFC 3550 §6.4.1) maps an SSRC's RTP
  timestamp to the sender's wall clock. Reports are kept until the matching
  stream's first packet, including reports for a restarted sender's new SSRC
  carried across `for_next_source`. A report with an NTP timestamp of 0 has no
  wall clock and is ignored. At most 16 reports for SSRCs without a stream are
  kept, since anyone who reaches the RTCP port can name any SSRC.
- **Holding**: a stream holds its ordered packets until a report for its SSRC
  arrives or `HOLD_TIMEOUT_US` (1 s) passes from its own first packet's arrival
  time, supplied by the caller (`push_arrived`, `push_rtcp`). Other streams keep
  flowing. The reorder buffer keeps its existing 256-packet / 200 ms limits, and
  the H.264 access-unit limits (8192 NALs, 16 MiB) apply when the held items are
  handled; `finish` releases whatever is still held.
- **Timeline**: the first released stream fixes the timeline. A stream with a
  report starts at `TIMELINE_LEAD_US` (10 s), then a later stream with a report
  is placed at `TIMELINE_LEAD_US` plus the difference between their captured
  wall-clock times. The lead keeps a stream captured slightly earlier than the
  first one non-negative; `BroadcastWriter` anchors its capture origin at the
  first sample's arrival time, so the lead shifts PTS and capture origin
  together and leaves capture timestamps unchanged. Without a report the first
  stream starts at 0. A later stream that cannot be compared with the first one
  starts where the first one did.
- **Sanity**: when the difference between the report-derived wall-clock offset
  and the offset of the first packets' arrival times exceeds
  `MAX_STREAM_CLOCK_SKEW_US` (10 s), the senders' clocks are unrelated. The
  later stream ignores its report, starts where the first one did, and logs one
  `WARN`.
- **Arrival time**: `arrival_of(pts)` returns when a sample would have arrived
  without the hold, so a caller that anchors capture time to arrival does not
  add the hold to it.
- **Immutable once released**: later reports never move a stream that has
  already been released, and there is no drift correction. Per-stream packet
  ordering, loss handling and codec behavior are unchanged.

SDP parsing reads `a=rtcp-mux` (RFC 5761) and `a=rtcp:<port>` (RFC 3605) so
callers can route RTCP; the muxer writes `a=rtcp-mux`.

## MP4 Fragmented to Progressive Conversion

`mp4::ProgressiveMp4` builds a progressive MP4 plan from the top-level atoms of a fragmented MP4 without holding media data. The caller feeds the source `moov` and each complete `moof`/`mdat` pair; `finish` returns the header bytes (`ftyp`, `moov`, `mdat` header) and the source file ranges to copy after them. It is sans-IO and codec-agnostic: each track's `stsd`, `hdlr`, media header, `dinf` and other movie metadata are copied, `mvex` is dropped, and the sample tables (`stts`, `ctts`, `stsz`, `stsc`, `co64`, `stss`) are built from each track's samples stable-sorted by decode time while the media bytes stay in source order. Chunks are runs of one track's samples consecutive in both the sample table and the output bytes, so chunk offsets may point backwards. The movie timescale is 1,000,000 and each track gets a version 1 edit list: an empty edit delays it to its first presentation time (omitted when zero), then a media edit starts at the smallest composition time relative to the first decode time and lasts until the largest presentation end. A negative smallest composition time fails conversion. Reading the edit rounds the delay back to a media-tick origin and converts the combined ticks once, so source decode and presentation times survive exactly. A progressive `moov` read with an unknown file size rejects uniform-size sample tables past 2^22 samples across all tracks; tables that list every size are bounded by their own bytes. An `mdat` past 4 GiB uses the 64-bit size header.

`ProgressiveMp4` accepts only complete, well-formed fragments: the source `moov` must hold only `mvhd`, `trak`, `mvex` and `udta`, with supported tracks whose handlers match their media; every `moof` and `traf` child list must consume its parent exactly; every `traf` needs a `tfdt` and at least one `trun` with samples; and the fragment's samples must cover its `mdat` payload exactly once with at least one sample, without gaps, overlaps or leftover bytes. A track whose start time microseconds cannot hold exactly (media timescales above about 500,000) is rejected too.

`mp4::Demuxer` keeps its fragmented mode and switches to streaming progressive mode when a `moov` has no `mvex` and carries sample tables. In that mode it requires `moov` before `mdat`, applies the edit list, emits samples in file order with their table times, and buffers only the current sample instead of the whole `mdat`. A progressive file with `mdat` before `moov` fails with a clear error. When a later sample in the same `push` is invalid, it returns the events already decoded and defers the error to the next `push` or `finish`. `Mp4Index::parse` performs edit-list, expansion and rebasing arithmetic without overflow, returns an error for hostile edit times, and rejects a `moov` that lists no samples, such as a fragmented file's.

## Muxers Kept Ahead of Their Callers

`flv::Muxer`, `mpegts::Muxer`, and `Transmuxer` currently have no callers in workspace services:
- Ingest bridges only demux FLV and MPEG-TS.
- `recorder` writes fragmented MP4 while recording and converts closed files to progressive MP4 for upload.

These muxers remain in the crate because FLV and MPEG-TS output is planned.
