# [XS] Make the GOAWAY move test of `relay_connection` stable

Next: at `crates/broadcast/src/relay_connection.rs:743`, wait for relay B's requests instead of leaving the loop once relay B has a session.

## Goal

`go_away_moves_the_broadcast_to_the_named_relay_and_closes_the_old_session` passes 50 of 50 runs of `cargo test -p broadcast`.
It failed 7 of 50 at 8e7f5f4d6 on 2026-12-16.

## Plan

Suspected cause: the loop ends on relay B's session, which can come before the PUBLISH_NAMESPACE the test asserts. Confirm it from a failing run first.
