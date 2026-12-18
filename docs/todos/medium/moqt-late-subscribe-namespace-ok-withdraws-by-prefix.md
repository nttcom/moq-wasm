# [S] Keep live namespace subscriptions when a draft-14 late SUBSCRIBE_NAMESPACE_OK is withdrawn

Next: in `crates/moqt/src/modules/moqt/version/draft14.rs:812`, skip the UNSUBSCRIBE_NAMESPACE when a carried record or another request still holds the prefix on that connection.

## Goal

A timed-out SUBSCRIBE_NAMESPACE whose OK arrives late no longer ends another subscription for the same prefix. Today the late OK sends UNSUBSCRIBE_NAMESPACE by prefix (draft-14 keys by namespace only), unchecked against `carried.namespaces` or `SessionContext::namespace_writes`, so an earlier or concurrent subscription for that prefix is ended while its record stays (found by reading the code, not reproduced).

## Plan

Check the records under `namespace_writes`, as `Subscriber::forget_and_withdraw` does in `crates/moqt/src/modules/moqt/domains/subscriber/namespace.rs`.
