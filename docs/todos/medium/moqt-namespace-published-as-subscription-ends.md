# [S] Send PUBLISH_NAMESPACE when SUBSCRIBE_NAMESPACE ends before its NAMESPACE

Next: reproduce by closing the subscription's sender between the lookup and the send in `advertise_namespace` (`crates/moqt/src/modules/moqt/version/draft18/namespace_subscriptions.rs:152`).

## Goal

`publish_namespace` announces the namespace with an ordinary PUBLISH_NAMESPACE, as when the request ended just before the lookup, instead of returning `Err(Send(ClosedStream))` on a live session with nothing announced.
Found by reading.
