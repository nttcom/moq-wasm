# [S] Key `OriginalPublisher` sessions by a monotonic ID instead of `Arc::as_ptr`

Next: add an `AtomicU64`-backed session ID to `SessionContext` (`crates/moqt/src/modules/moqt/domains/session_context.rs:42`), return it from `session_key` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs:1261`), and remove `_session` from `OutletState::Released` (`:285-288`).

## Goal

A session whose peer unsubscribed from a `PUBLISH` can drop immediately when closed instead of staying alive in `OutletState::Released` until `end_track` or a later-generation `publish`.
Today `SessionKey` is `Arc::as_ptr(session) as usize`, so `OutletState::Released` holds a strong `Arc<SessionContext>` only to prevent pointer reuse.
