# [S] Do not record a PUBLISH_NAMESPACE whose request stream already ended

Next: reproduce on draft-18 by holding `announce` at `NamespaceStep::Record` (`crates/moqt/src/modules/moqt/domains/publisher.rs:143`) while the peer sends PUBLISH_NAMESPACE_OK and FIN.

## Goal

`publishes_namespace` is false once the peer ended the request. `forget_cancelled_namespace` (`crates/moqt/src/modules/moqt/version/draft18/request_streams/outgoing.rs:548`) can run before `announce` records the namespace, which then stays.
Found by reading. A GOAWAY reaches the same race wherever it forgets the record.
