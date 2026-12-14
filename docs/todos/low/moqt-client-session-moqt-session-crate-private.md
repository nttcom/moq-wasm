# [L] Make `client::Session::moqt_session` crate-private

Next: schedule the visibility change for a breaking release of the Rust SDK. Check external users of `moqt_session()` before removing access.

## Goal

No crate outside `moqt` reaches the `moqt::Session` a `client::Session` wraps.

## Status

The SIP gateway and its E2E client pass `client::Session::subscriber()` to `BroadcastReader::run_with_subscriber`. The recorder and egress gateway own low-level sessions directly. Neither needs access to a wrapped session.
