# [S] Deliver what was sent before `Session.close` in the browser

Next: decide the API, then write a failing test that sends an object, closes its subgroup and calls `Session.close` (`sdk/js/wasm/session.rs:451`).

## Goal

An object sent just before the page closes the session reaches the relay. Today `Session.close` calls `close_with_error`, which discards data the peer has not acknowledged; the Rust and Python SDKs use `moqt::Session::close`, which waits up to 2 s for it.
Found by reading.

## Plan

Open question: `close` returns nothing today. Waiting needs a promise, and a page that is unloading may not live to see it.
