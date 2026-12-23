# [S] Close a draft-14 session when a response has the wrong type

Next: make the callers' `_ => Err(RequestFailure::ProtocolViolation(..))` arms, such as `crates/moqt/src/modules/moqt/domains/subscriber.rs:119`, close the connection too, in one shared place.

## Goal

A peer that answers a request with another request's response type ends the session with `PROTOCOL_VIOLATION`, whenever the answer arrives. Today a waiting caller only gets an error and the session stays open, while a late answer (`version/draft14.rs:929`) and any draft-18 answer (`version/draft18/request_streams/outgoing.rs:216`) close it.

## Plan

draft-14 names no required reaction, so this is for consistency. The six arms are in `subscriber.rs`, `subscriber/{subscribe,fetch,namespace}.rs`, `publisher.rs` and `pending_publish_namespace.rs`.
