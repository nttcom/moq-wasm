# `tracing` for RTP Sender Report Warnings (`mediapack`)

**Status:** Accepted (2026-12-15)

## What

Add `tracing` as a dependency of `mediapack`. `rtp::Demuxer` logs one `WARN`
when sender reports from two streams disagree with their packet arrival times
by more than the clock sanity limit, so it ignores the reports and starts the
stream without alignment.

## Context

A sender report maps an RTP stream to the sender's wall clock. Two streams of
one sender are aligned by the difference of those wall clocks. Senders exist
whose streams carry unrelated clocks (for example independently configured
NTP clocks), and aligning those streams would place one of them hours away
from the other. The demuxer is the component that compares the report offset
with the packet arrival offset.

## Alternatives

- **Return a warning with every `MediaEvent` or call:** Changes the return
  type of `push_arrived` and `push_rtcp` for a diagnostic that no caller
  branches on.
- **Log in `ingest-gateway`:** The service does not see the report offsets;
  the demuxer owns the comparison.

## Decision

Depend on `tracing` and log the ignored-report event at `WARN` from
`rtp::Demuxer`. `tracing` is already in the workspace lock and supports wasm32,
adding no new crate to the dependency tree.
