# [M] Stop SUBSCRIBE upstream waits from blocking the relay session worker

Next: decide how to move upstream creation waits out of `SessionWorker::run` (`services/relay/src/modules/control_plane/session_workers/session_worker.rs:81-115`) starting from `get_or_create_upstream_subscription` (`services/relay/src/modules/control_plane/sequences/subscribe.rs:454`).

## Goal

A slow upstream publisher or route lookup on one `SUBSCRIBE` does not stall the same session's `UNSUBSCRIBE`, `SUBSCRIBE_UPDATE`, or token refresh.
Today `wait_for(|state| *state != CreationState::Creating)` (`subscribe.rs:454`) plus `watch(...).await` and `resolve(...).await` in `create_upstream_subscription` (`subscribe.rs:515-525`) run serially inside `SessionWorker` (`session_worker.rs:81-115,354-368`) for up to the 10 s control timeout (`crates/moqt/src/modules/moqt/version.rs:93`).
`docs/architecture/relay/architecture.md:97` exempts `FETCH`, `PUBLISH_NAMESPACE` replies, and `PUBLISH` from serial awaiting, but not `SUBSCRIBE`.

## Plan

Open decision: how to detach the upstream `SUBSCRIBE` wait without breaking ordering against `UNSUBSCRIBE` and joining `FETCH` on the same request ID.
Options: (1) offload `watch`/`resolve`/`wait_for` to a background task that hands the result back through a mailbox event like `SessionEvent::RendezvousEnded` (`session_worker.rs:194`), registering a cancellable in-flight entry in session order first, or (2) keep `SUBSCRIBE` serial and document the bound and trade-off in `docs/architecture/relay/architecture.md:97`.
