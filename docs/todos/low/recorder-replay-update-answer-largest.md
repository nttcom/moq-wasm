# [XS] Tell the Largest Object when a replay accepts a SUBSCRIBE_UPDATE

Next: answer with `handler.ok(Some(track.last()))` in the `SessionEvent::SubscribeUpdate` arm of `serve` (`services/recorder/src/replay.rs`).

## Goal

The replay's REQUEST_OK carries LARGEST_OBJECT, which draft-18 §10.2.11 requires once the track has objects.
Today the handler is dropped unanswered, which sends REQUEST_OK without it.

## Plan

A test subscribes on draft-18, turns Forward on with `Subscriber::send_forward_update` and checks that the returned future resolves to the track's last Location.
