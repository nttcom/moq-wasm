# [XS] Report DUPLICATE_SUBSCRIPTION from the browser SDK

Next: give `DuplicateSubscription` the code `0x19` at `sdk/js/wasm/session.rs:1088`, as `sdk/python/src/errors.rs` does.

## Goal

An application can tell a duplicate subscription from other failures. The browser SDK converts it to its own error code numbers, which have none for it, and reports `0`.
