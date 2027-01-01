# [S] Read the Largest Object once for an update that waits for no publisher

Next: in `SubscribeUpdate::handle` (`services/relay/src/modules/control_plane/sequences/subscribe_update.rs:72`), pass the Largest Object read after `mark_resuming_delivery` to `apply`, and keep `TakenAt` for updates that wait.

## Goal

An object that arrives while an update turns Forward on is sent, also when a later one is evicted before the update is applied. Today the Largest Object moves past the evicted one, so the earlier, still cached object is never sent. A draft-14 viewer is not told.
Reproduced 2027-01-01 by running the steps of `handle` one by one. It is almost impossible in production: both arrivals and an eviction must fall within about 2 µs while the memory cap is full.

## Plan

It also makes the code simpler. A trial passed the `control_plane` tests. A draft-18 answer then no longer counts an object evicted in that window; it is sent live instead.
