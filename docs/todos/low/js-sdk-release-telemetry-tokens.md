# [S] Release the tokens that the telemetry of the JS SDK keeps

Next: drop the entry of a closed session from `SCOPE_TOKENS` (`sdk/js/wasm/log_sink.rs:22`), and cap `rejectedTokens` (`sdk/js/src/core/telemetry.ts:74`).

## Goal

A page that stays open and reconnects does not keep every session token in memory. Today `SCOPE_TOKENS` keeps one token per session, and `rejectedTokens` keeps every token that the telemetry server answered with 401, until the page closes. Found by reading; the growth was not measured.

## Plan

Open question: logs that arrive after the close still need the session's token, so the entry cannot go away at the moment of closing.
