# [M] Give each relay session one outbound queue, owned by `SessionEntry`

Next: move the `SessionQueues` entry next to `mailbox_sender` at `services/relay/src/modules/session/session_repository.rs:34`.

## Goal

A session's outbound messages wait in two queues outside `SessionEntry` (`NamespaceRegistry`, `ControlMessageForwarder`): the 16,384 limit applies twice, cleanup must drop both, and a push after cleanup creates a queue for a session that left.
One queue owned by `SessionEntry` removes all three. No harmful case is known.

## Plan

Trade-off: an upstream `SUBSCRIBE` waits for its publisher's queue (`SessionQueues::flushed`), so it would then also wait for the announcements queued to that publisher.
