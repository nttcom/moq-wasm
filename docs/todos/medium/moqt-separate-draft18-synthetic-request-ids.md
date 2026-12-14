# [S] Separate draft-18 synthetic `NAMESPACE` Request IDs from peer Request IDs

Next: in `crates/moqt/src/modules/moqt/version/draft18.rs:197`, `:374-384`, and `:656`, stop testing synthetic IDs by comparing against the `u64::MAX` countdown `synthetic_request_id` in `send_on_incoming`.

## Goal

A peer sending a valid Request ID near `u64::MAX` (e.g. odd `u64::MAX` from a server, or even `u64::MAX - 1` from a client, draft-18 §10.1) still receives its response on its incoming request stream even after `NAMESPACE` announcements arrive.
Today `accept_peer_request_id` (`draft18.rs:374`) accepts any unused ID of the peer's parity, so once `synthetic_request_id()` (`request_streams/outgoing.rs:372`) counts past it, `is_synthetic` returns `true` and `send_on_incoming` silently drops the response without closing the stream.

## Plan

Either mark `PublishNamespaceHandler` / `ResponseGuard` as no-response for `NAMESPACE` announcements so they never call `send_on_incoming`, or check `requests.incoming` / a separate synthetic set instead of an integer threshold.
