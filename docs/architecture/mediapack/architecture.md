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

## Muxers Kept Ahead of Their Callers

`flv::Muxer`, `mpegts::Muxer`, and `Transmuxer` currently have no callers in workspace services:
- Ingest bridges only demux FLV and MPEG-TS.
- `recorder` only writes fragmented MP4.

These muxers remain in the crate because FLV and MPEG-TS output is planned.
