# [S] End a reader in an open subgroup stream when its `Session` is dropped

Next: decide whether dropping `Session` closes the connection while a `Subscriber` or `Publisher` handle is held (`crates/moqt/src/modules/moqt/domains/session.rs:283`).

## Goal

`TrackReader::next_object` returns `None` once `Session` is dropped, also in the middle of a subgroup stream. Today the held handle keeps the connection open, so the reader waits for that stream; reproduced on draft-14 and draft-18.
So does a group-start reader between FETCH_OK and the FETCH stream.
In a draft-18 session that follows GOAWAY, dropping `Session` right after a reader ended with `PUBLISH_DONE` can also make `Subscription::done` report `None`: the event has not passed the session's router yet.

## Plan

Open question: closing on drop also cuts a stream that a held `Publisher` is still sending.
