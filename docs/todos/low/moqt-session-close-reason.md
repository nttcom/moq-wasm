# [S] Let `moqt::Session` say whether it has already closed

Next: approve the method below, then replace its hand-written copies.

## Goal

A caller whose track ended asks, without waiting, whether the session was lost. Today each one polls `tokio::task::unconstrained(session.closed()).now_or_never()`, and leaving out `unconstrained` makes a closed session look open once the task's budget is spent.

## Plan

- Add `Session::close_reason() -> Option<TransportClose>` to `moqt::Session` and `moqt::client::Session` (as quinn's `Connection::close_reason`): `None` while the session is open, reconnecting included.
- Use it in `crates/broadcast/src/following.rs`, `services/recorder/src/relay.rs`, `services/egress-gateway/src/main.rs`, `examples/rust/moq-cli/src/transport/session.rs` and `sdk/python/src/session.rs`.
