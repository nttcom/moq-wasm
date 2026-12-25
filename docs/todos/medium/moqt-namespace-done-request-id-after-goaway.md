# [S] Report a withdrawn namespace by the request ID the application was given

Next: write a failing test on a draft-18 session that follows GOAWAY, then map the ID at `crates/moqt/src/modules/moqt/version/draft18/request_streams/outgoing.rs:457`.

## Goal

`PublishNamespaceDoneHandler::request_id` equals `PublishNamespaceHandler::request_id`, as its doc says.
Today the first is the wire ID and the second the logical ID, so they differ after a GOAWAY move, and for NAMESPACE messages already on the first connection. Found by reading the code, not reproduced.

## Plan

Map the wire ID with `Connection::logical_request_id` there, at `crates/moqt/src/modules/moqt/version/draft18/request_streams/incoming.rs:547`, and in `Subscriber::unsubscribe_namespace` (`crates/moqt/src/modules/moqt/domains/subscriber/namespace.rs:178`).
