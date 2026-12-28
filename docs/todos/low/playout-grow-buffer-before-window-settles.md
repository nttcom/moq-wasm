# [M] Bring late video into step before the first 10 s have passed

Next: `excess_micros` in `crates/playout/src/live_playout.rs`, which answers `None` until the jitter window has settled.

## Goal

A broadcast whose video arrives more than 150 ms after its sound shows pictures up to that much late for its first 10 s (about 330 ms with the iOS simulator's software encoder), then they are in step.

## Plan

`sdk/js/src/media/player/jitterBuffer.ts` waits the same way: change both players together.
Open question: grow at once for video that trails steadily, without growing for a single slow start-up frame.
