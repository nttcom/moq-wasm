# [M] End an origin subscription with PUBLISH_DONE at its End Group

Next: decide when to end it in `queue_sends` (`crates/moqt/src/modules/moqt/domains/original_publisher.rs`).

## Goal

The subscriber gets PUBLISH_DONE SUBSCRIPTION_ENDED once the track passes the End Group, as `Subscriber::end_before_group` documents; the origin withholds the objects but keeps the subscription.
Until then a `publish_on_demand` track keeps being produced for a subscription past its End Group, and a JS player connected straight to the origin keeps the subscription of the rendition it switched away from (`videoSwitcher.ts`). The stream of a group an update cut off also stays open until the next write. That write resets it, so moving the End Group out afterwards does not bring back the rest of that group.

## Plan

Ending it gives up resuming when a draft-18 update moves the End Group out after it was passed; the relay ends it (`egress/scheduler.rs` `EndGroupReached`).
