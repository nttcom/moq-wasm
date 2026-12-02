# [S] Stop sending a child-namespace SUBSCRIBE only to a parent-namespace publisher that never answers

Next: check which sessions `client_publishers_of` returns for `anon/e2e/<id>/phone/phone/call-1` at `services/relay/src/modules/control_plane/upstream_publisher_resolver.rs:69`, and in what order.

## Goal

`remote-broadcast-e2e.spec.ts` "a phone call that hangs up ends its control track after the hangup" passes reliably. Today it fails on master too (run 46828662607, PR #2320 run 46866302273): the relay sends SUBSCRIBE `catalog`/`call` in `.../phone/phone/call-1` to the camera page session, which publishes only `anon/e2e/<id>`, and it times out after 10 s.

## Plan

Open: is the parent-namespace publisher a legitimate target (draft-18 §9.5 prefix match) that should answer with an error, or should the relay prefer or wait for the exact-namespace publisher?
