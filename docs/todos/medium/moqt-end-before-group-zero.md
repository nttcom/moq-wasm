# [S] End the subscription when `end_before_group` is given group 0

Next: write a failing test for `end_before_group(&subscription, 0)`, then decide its result at `crates/moqt/src/modules/moqt/domains/subscriber/update.rs:195`.

## Goal

`end_before_group(0)` does not leave the subscription open. Today it sends End Group 0, which means open-ended (draft-14 §9.10), and the JavaScript and Python SDKs expose the same call. Found by reading the code, not reproduced.
