# [S] Wake the tasks that wait for a stream's end when it is reset

Next: over QUIC, close a subgroup, start `Session::close`, reset the subgroup and assert that the close returns at once (`crates/moqt/src/modules/moqt/data_plane/stream/unacknowledged_streams.rs`, `SharedSendStream::stopped`).

## Goal

`Session::close` and `acknowledged` end once the stream is reset. Today quinn does not report an acknowledged reset, so `close` waits for its full 2 s and `acknowledged` until the connection ends; WebTransport is the same, QMux is not affected.
Found by reading.

## Plan

`poll_stopped` answers `None` after a reset, as QMux does, and `StreamSender::reset` wakes the waiters.
