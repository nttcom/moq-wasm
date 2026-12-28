# [S] Close two races between a priority update and the pick of a stream to reset

Next: read the open's own priority inside the pick and again after it (`services/relay/src/modules/data_plane/egress/preemptible_streams.rs`, `preempt_below`).

## Goal

An update that lands while an open picks does not let a group reset a better-ranked group of its own subscription (345 to 1,092 times in 40,000 to 90,000 updates with the parts alone, 0 in 8,000 rounds with real `GroupSender`s, measured 2026-12-28).
A stream raised and lowered again before its task runs still wakes a waiting open that passed it over: `LivePriority::changed` compares values, so it misses the round trip and the open waits until something else changes.
