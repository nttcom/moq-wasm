# [S] Skip a stream's payload until its first PES start in the MPEG-TS demuxer

Next: in `crates/mediapack/src/mpegts/demuxer.rs:119`, drop a stream's payload until its first `payload_unit_start` packet instead of queuing it.

## Goal

An SRT caller that reconnects mid-stream publishes on its first attempt. Today the demuxer queues the tail of the PES in flight when the PMT registers the stream and fails with `PES packet missing start code prefix`, so `ingest-gateway` drops the caller: 31 of 37 relay sessions in 8 s of a reconnecting GStreamer `srtsink` (measured locally).

## Plan

Then revisit "Non-blocking startup" in `docs/architecture/ingest-gateway/architecture.md`: its backlog rule assumes the demuxer rejects a mid-PES start.
