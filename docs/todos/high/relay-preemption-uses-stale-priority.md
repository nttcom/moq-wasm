# [M] Preempt the stream that ranks lowest now, not the one that did when the open began

Next: make a waiting open look again when a rank changes; it calls `preempt_below` only on its first poll (`services/relay/src/modules/data_plane/egress/group_sender.rs`, `open_stream`).

## Goal

A stream blocked in a write, or closed and unacknowledged, is ranked by its current priority: today one raised 255→10 is reset by an open at 64 while a stream at 200 stays, and one lowered 10→200 is never reset (each reproduced 2026-12-28).
A waiting open also resets a stream that drops below it later. In descending group order a new group missed the older idle group of its subscription in 130 of 200 runs, because the older group's task had not re-ranked yet.

## Plan

Open: re-rank during writes and in `drained` too, or let `PreemptibleStreams` read each stream's priority when it picks, which also closes the race.
