# [M] Name and document the `Session` that outlives MoQT sessions

Next: write the doc comment of `Session` (`crates/moqt/src/modules/moqt/domains/session.rs:34`, none today): with `follow_go_away` it spans the MoQT sessions of successive connections.

## Goal

A reader can tell which state belongs to one MoQT session (subscriptions, request ids) and which to the object that follows GOAWAY and reconnects.
In the draft a session is one connection; `.agents/rules/coding-style.md:31` asks for draft terminology in MoQT state.

## Plan

`docs/architecture/moqt/session-migration.md` explains the object; the type does not. `OutletState::Released` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs`) was a mix-up of this kind: a fact about one subscription keyed by the long-lived object, so it now also holds a connection generation.
Open: a name that does not collide with the draft's "session". Depends on `low/moqt-reconnect-policy-layer.md`.
