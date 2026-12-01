# [S] Explain and fix the flaky connect span assertion in the Rust SDK telemetry test

Next: run `for i in $(seq 20); do cargo test -q -p moq-wasm --lib telemetry::tests::a_log_under; done` under load and read `sdk/rust/src/telemetry.rs:149`.

## Goal

`a_log_under_a_session_is_posted_with_its_token_and_one_outside_without` passes every run. It failed about 1 in 10 runs of `cargo test -p moq-wasm --lib` and under `cargo llvm-cov`. The report holding "inside the session" had the session's token and its connect logs, but `spans: []`.

## Plan

The cause is not yet known. One guess is that the root `moqt.session.connect` span (`crates/moqt/src/modules/moqt/domains/session_creator.rs:55`, `parent: None`) gets to the batch after the report holding the log is built, or ends up in a separate report. The test assumes both are in one report. Reproduce it and explain the mechanism before changing the test or the layer.
