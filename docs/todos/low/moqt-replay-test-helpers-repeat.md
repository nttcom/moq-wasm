# [M] Share the recording transport and peer helpers of the draft-18 replays

Next: move the recording transport at `crates/moqt/src/modules/moqt/version/draft18/request_streams/incoming/model_based_tests/transport.rs:62` into `crates/moqt/src/modules/test_support/`.

## Goal

One recording transport and one set of scripted-peer helpers, not copies (paths under `crates/moqt/src/modules/moqt/version/`).
Transport: `draft18/request_streams/incoming/model_based_tests/transport.rs:62-125`, `draft18/request_streams/outgoing/model_based_tests.rs:540-596`, `draft18/served_fetch/model_based_tests.rs:113-182`.
Peer: `draft18/request_streams/incoming/model_based_tests/peer.rs:86-105,124-140`, `draft18/request_streams/outgoing/model_based_tests.rs:318-332`, `draft18/served_fetch/model_based_tests.rs:222-241`, `draft18.rs:4622-4628`.
