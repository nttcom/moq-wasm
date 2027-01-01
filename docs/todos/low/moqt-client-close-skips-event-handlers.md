# [XS] Let added event handlers see the session end that the application caused

Next: decide whether `client::Session::close_with_error` should pass `Disconnected` on, at `crates/moqt/src/modules/client/session.rs:591`.

## Goal

An `EventHandler` added with `add_handler` sees `ProtocolViolation` and `Disconnected`, as `moqt::Session::close_with_error` documents. Today `close_with_error` and `close` abort the event loop first, so it sees neither.
Found by reading.

## Plan

Open: `add_handler` says "until the session ends", so documenting this may be enough.

## What was tried

Telling the handlers from `close` gave them `Disconnected` twice when it ran while the peer's end was still being delivered.
Told handlers ended `wait_for_subscriber`'s hang, but `Broadcast::close` then failed after the app's own `session.close()`.
Telling the app's end from the peer's needs a public `client::Session::closed_by_application()`, which needs approval.
