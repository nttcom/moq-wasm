# [S] Do not carry a PUBLISH unsubscribed before it is recorded

Next: reproduce on draft-18 by answering a PUBLISH with PUBLISH_OK and UNSUBSCRIBE at once, then sending GOAWAY, at `crates/moqt/src/modules/moqt/domains/publisher.rs:275`.

## Goal

A PUBLISH the application was told is unsubscribed is not sent to the next server: the router can handle the UNSUBSCRIBE before `publish` records the subscription, which then keeps its target and is carried with no one sending on it.
