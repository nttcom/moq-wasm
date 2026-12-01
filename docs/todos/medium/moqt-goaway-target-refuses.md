# [S] Decide what a session does when the connection a GOAWAY names cannot be opened

Next: choose the behaviour after `migration failed; staying on the current connection` (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:333`), which tries once and never again.

## Goal

A client of a relay that restarts in place (GOAWAY with an empty URI, meaning "reconnect to the same URI once the relay is back") is connected again after the restart without the application's help.
On 2026-12-01 a publisher's one attempt, 0.5 s after the GOAWAY, was refused because the relay had stopped accepting; it reconnected 45 s later only because the relay vanished without closing the connection.

## Plan

Open: retry with the reconnect backoff while the old connection lasts, or reconnect when the old connection closes with GOAWAY_TIMEOUT. `reconnects` (`migration_task.rs:345`) reconnects only without a termination code or on EXPIRED_AUTH_TOKEN, so a relay that closes as designed ends the session: a supervised process restarts, a browser page does not.
Decide together with `low/moqt-reconnect-policy-layer.md`.
