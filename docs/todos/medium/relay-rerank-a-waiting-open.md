# [M] Move a waiting open in the credit queue when its priority changes

Next: let a queued open change its place; it is fixed when the open starts (`StreamOpenQueue::open`, `crates/moqt/src/modules/moqt/data_plane/stream/stream_open_queue.rs`).

## Goal

A waiting open raised from 200 to 10 gets the next stream credit before an open at 64.
Today it stays at 200 in the queue, so the credit of the stream it resets at its new priority can go to the open at 64 (found by reading, not reproduced).
