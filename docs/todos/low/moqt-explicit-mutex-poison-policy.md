# [S] Make `moqt` mutex poison handling explicit instead of hiding it behind `lock`

Next: audit the call sites of `crates/moqt/src/modules/extensions/mutex.rs:6` (`lock`) and `crates/moqt/src/modules/moqt/domains/session/migration_task.rs:542`, and either rename `lock` to name poison recovery or switch multi-field state to panic on poison.

## Goal

A reader can tell at every call site whether a `std::sync::Mutex` propagates poison or recovers from it, and multi-field state cannot be read half-updated after a panic.
Today `mutex::lock` silently calls `PoisonError::into_inner()` behind a plain name across 13 files—including multi-field tables (`CarriedIds`, `CarriedRequests`, `TrackSubscriptions`, `StreamOpenQueue`)—while sibling mutexes (`fetch_notification_map`, `draft18::ControlChannel::requests`, `draft14::inflight_requests`) call `.expect("... poisoned")`.
