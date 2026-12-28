# [M] End an origin subscription with PUBLISH_DONE at its End Group

Next: decide when to end it in `queue_sends` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs`).

## Goal

The subscriber gets PUBLISH_DONE SUBSCRIPTION_ENDED once the track passes the End Group, as `Subscriber::end_before_group` documents; the origin withholds the objects but keeps the subscription.

## Plan

Ending it gives up resuming when a draft-18 update moves the End Group out after it was passed; the relay ends it (`egress/scheduler.rs` `EndGroupReached`).
