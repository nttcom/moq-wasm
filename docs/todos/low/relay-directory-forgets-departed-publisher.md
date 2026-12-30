# [S] Forget a departed publisher inside the directory

Next: pass the `TrackCacheStore` into `pending_producer_ended` (`services/relay/src/modules/directory.rs:660`), `attempt_overdue` and `publish_handled`, and call `publisher_left` there.

## Goal

No caller can miss the cleanup. Today these three return `true` when the track ended and four callers must then call `publisher_left`; one that ignores the `bool` keeps the old Largest Object, with no compiler warning.

## Plan

Call `publisher_left` after the track's lock is released: it takes that lock again.
