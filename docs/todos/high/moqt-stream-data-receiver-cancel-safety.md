# [M] Make `StreamDataReceiver::receive` cancel-safe

Next: decide whether a later `receive` resumes an in-progress object or `StreamDataReceiver` keeps the partial payload across calls (`crates/moqt/src/modules/moqt/data_plane/stream/stream_data_receiver.rs:97`), then remove the `unreachable!` at `stream_data_receiver.rs:110`.

## Goal

Dropping the `StreamDataReceiver::receive` future while it awaits `receive_payload` (line 105) must leave the receiver usable: today the next `receive` sees the leftover `SubgroupPart::Payload` and panics at `unreachable!("a payload part outside an object")` (line 110), or the partial payload bytes and the ledger's `PayloadHasher` disagree because `receive_payload`'s local `BytesMut` was dropped.

## Plan

`StreamDataReceiver::check` already updates `self.arriving`'s hasher as payload parts arrive, so the partial object state can live on the receiver instead of in a local `BytesMut`. Cover dropping the future after `ObjectStart`, after a non-final `Payload`, and after the final `Payload` in a unit test.
