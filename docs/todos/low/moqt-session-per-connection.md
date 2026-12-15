# [XL] Make `moqt::Session` one connection and follow GOAWAY in an internal layer

Next: when a task has to change this layer, such as draft-22's relay switchover, list which `SessionContext` fields (`crates/moqt/src/modules/moqt/domains/session_context.rs:43`) a session that never migrates needs.

## Goal

`moqt::Session` is the draft's session, one connection, as `Connection` (`domains/connection.rs:54`) already is inside. An internal layer holds the old and new sessions, the logical IDs and `GroupCutover`; applications see only `client::Session`.
In that layer, when to reconnect (60 s limit and backoff, `domains/session/migration_task.rs:50`) is a part of its own, apart from how requests move.

## Plan

Decided 2026-12-15: do not move the migration into `client::Session`, which would expose `moqt`'s ID translation and object sinks to it, and do not add reconnect options, since no caller needs another policy.
`relay` keeps using `moqt::Session` directly. `recorder`, `egress-gateway` and `CatalogReader` use it and rely on it following GOAWAY, so they move to `client::Session` first.
Waits for a need: on 2026-12-15 no bug was traced to the current layers.
