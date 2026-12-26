# [XS] Let added event handlers see the session end that the application caused

Next: decide whether `client::Session::close_with_error` should pass `Disconnected` on, at `crates/moqt/src/modules/client/session.rs:591`.

## Goal

An `EventHandler` added with `add_handler` sees `ProtocolViolation` and `Disconnected`, as `moqt::Session::close_with_error` documents. Today `close_with_error` and `close` abort the event loop first, so it sees neither.
Found by reading.

## Plan

Open: `add_handler` says "until the session ends", so documenting this may be enough.
