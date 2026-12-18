# [S] Back off RTP relay retries after a failure that is not a refusal

Next: pick a back-off for the `PublishError::Failed` arm at `services/ingest-gateway/src/listen/rtp.rs:109`.

## Goal

A relay that is down, answers `INTERNAL_ERROR`, or times out gets a bounded number of attempts from one RTP stream, not one per received datagram.
Measured 2026-12-18 against `RefusingRelay`: `INTERNAL_ERROR` at `CLIENT_SETUP` took 100 relay sessions for 100 queued datagrams (454 ms) and 200 for 2 s at 100 datagrams/s; refused QUIC handshakes took 100 attempts in 360 ms.

## Plan

`REFUSAL_HOLD` (5 s) alone does not fit: it would drop 5 s of datagrams after every relay restart, which "SRT order" in the architecture doc avoids. `pull.rs` doubles its RTSP retry delay from a minimum and resets it after a long run; the first retry after a session that ran should stay immediate.
