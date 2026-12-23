# [M] Keep a media source publishing after the relay was down for a moment

Next: add a failing test that pushes media while the connection is lost, next to the publish queue tests in `crates/broadcast/src/publish_queue.rs`, and assert that the source publishes again after the reconnect.

## Goal

An SDK app that keeps pushing audio or video during a relay restart is heard again once the session reconnects (within 60 s). Today the source stops for good with `media publishing stopped: start group: timed out`, while the session itself recovers (seen with the Python SDK by restarting the relay).
The only subscription left fails to send, so `write_outcome` returns the error (`crates/moqt/src/modules/moqt/domains/original_publisher.rs:1199`) and the publish task ends on it (`crates/broadcast/src/writer.rs:116`).

## Plan

Open question: whether `OriginalPublisher` reports a write as not sent while the session reconnects, or `broadcast` drops media until the next keyframe on a lost connection. A session that ended must still stop the source.
