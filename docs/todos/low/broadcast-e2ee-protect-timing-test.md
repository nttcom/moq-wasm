# [XS] Stop the E2EE protect timing test failing on a busy machine

Next: at `crates/broadcast/src/e2ee.rs:2789`, decide whether the check stays a unit test, becomes a benchmark, or drops the 2 MiB size.

## Goal

`encryption_inside_write_transform_stays_short_for_typical_objects` does not depend on machine load. It failed with a 1.18 s median for 2 MiB against its 1 s bound on a shared Linux VM (debug build).
