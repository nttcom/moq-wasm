# [XL] Make `moqt::Session` one connection and follow GOAWAY in an internal layer

Next: look again when a new request kind needs its own row in that table, or when a migration bug appears that the table would not have prevented. Then list which `SessionContext` fields (`crates/moqt/src/modules/moqt/domains/session_context.rs:60`) a session that never migrates needs.

## Goal

`moqt::Session` is the draft's session, one connection, as `Connection` (`domains/connection.rs:64`) already is inside. An internal layer holds the old and new sessions, the logical IDs and `GroupCutover`; applications see only `client::Session`.
In that layer, when to reconnect (60 s limit and backoff, `domains/session/migration_task.rs:72`) is a part of its own, apart from how requests move.

## Plan

Decided 2026-12-15: do not move the migration into `client::Session`, which would expose `moqt`'s ID translation and object sinks to it, and do not add reconnect options, since no caller needs another policy.
`relay` keeps using `moqt::Session` directly. `recorder` and `egress-gateway` use it and rely on it following GOAWAY, so they move to `client::Session` first.
Decided 2026-12-30: keep the layers, although 12 of the 56 `fix(moqt)` commits since 2026-12-15 are about GOAWAY or migration. The table in `docs/architecture/moqt/session-migration.md` ("Requests during a move") is kept up to date instead.
