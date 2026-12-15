# [S] Stop the RTMP idle test from racing the paused clock

Next: complete the handshake in `a_client_silent_after_the_handshake_is_dropped` (`services/ingest-gateway/src/listen/rtmp/connection.rs`) before the clock is paused.

## Goal

The test passes in every run; on macOS it failed in 13 of 15 runs of master (2026-12-15) with `ConnectionReset`.
`start_paused` advances the clock whenever every task is idle, also while bytes are in flight on the real socket, so `IDLE_TIMEOUT` drops the connection during the handshake.
