# [L] Decide which layer owns reconnecting and following GOAWAY

Next: list what `MigrationTask` (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:80`) decides that no draft specifies (the 60 s `RECONNECT_LIMIT` at `:53`, the backoff, what is sent again) and which of it an SDK could own.

## Goal

State kept per MoQT session and state kept across connections live in separate places, so neither is keyed by the other's lifetime.

## Plan

A seamless relay switchover (draft-22 §7.6.1) needs something that holds two sessions at once, so the object stays; the question is its layer and its name (`medium/moqt-name-session-across-connections.md`).
Open. `medium/moqt-goaway-target-refuses.md` waits on this.
