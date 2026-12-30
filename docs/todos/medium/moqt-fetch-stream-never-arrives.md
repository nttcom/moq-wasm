# [S] End a FETCH whose stream never arrives

Next: bound the wait for the stream in `accept_fetch_receiver` (`crates/moqt/src/modules/moqt/domains/subscriber/fetch.rs:311`).

## Goal

After FETCH_OK, a FETCH stream reset before its header fails the receiver instead of leaving it waiting without a limit. Reproduced on draft-14, also before readers ended with their session.

## Plan

Open question: how long a peer may take between FETCH_OK and the stream.
