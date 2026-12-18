# [M] Make `StreamDataReceiver::receive` cancel-safe

Next: decide whether a later `receive` resumes an in-progress object or `StreamDataReceiver` keeps the partial payload across calls (`crates/moqt/src/modules/moqt/data_plane/stream/stream_data_receiver.rs:105`), then remove the `unreachable!` at `stream_data_receiver.rs:118`.

## Goal

Dropping the `StreamDataReceiver::receive` future while it awaits `receive_payload` (line 113) must leave the receiver usable: today the next `receive` sees the leftover `SubgroupPart::Payload` and panics at `unreachable!("a payload part outside an object")` (line 118), or the partial payload bytes and the ledger's `PayloadHasher` disagree because `receive_payload`'s local `BytesMut` was dropped. The same panic happens when the draft-14/18 reader fails after yielding an `ObjectHead` whose payload has not arrived (an object id overflow, for example) and the caller calls `receive` again: the next `receive` reads the leftover payload.

## Plan

`StreamDataReceiver::check` already updates `self.arriving`'s hasher as payload parts arrive, so the partial object state can live on the receiver instead of in a local `BytesMut`. Cover dropping the future after `ObjectStart`, after a non-final `Payload`, and after the final `Payload` in a unit test.
