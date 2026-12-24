# [S] Withdraw a draft-14 namespace once both of its carried announcements are refused

Next: decide which connections still hold the namespace in `forget_carried_namespaces` (`crates/moqt/src/modules/moqt/domains/session_context.rs`).

## Goal

After a GOAWAY move from A to B, the new connection B accepts the resent first PUBLISH_NAMESPACE and gets a second one for the same namespace; A then refuses the first and B the second. The client forgets the namespace but sends B no PUBLISH_NAMESPACE_DONE (draft-14 has no per-request withdrawal), so B keeps it open until B closes.
