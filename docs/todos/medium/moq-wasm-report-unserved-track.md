# [M] Tell the application when no subscription to a media source's track is established

Next: decide what `MediaSource::push_video` (`sdk/rust/src/media/media_source.rs:90`) reports when the relay takes the track on no connection; `send_object` returns `Ok(false)` for `WriteOutcome::NotSent` (`crates/broadcast/src/relay_connection.rs:486`) and logs nothing.

## Goal

An application can tell "no subscription to the track is established" from "sent", so a publisher that must always reach the relay can exit and let its supervisor restart it.
On 2026-12-01 moq-cli pushed video for 16 hours that was all dropped; the process stayed up, so systemd never restarted it, and nothing in its log said so.

## Plan

`demand_change` (`media_source.rs:156`) reports whether the track is wanted, not whether a subscription exists: a lost PUBLISH looks like "nobody watches", for an on-demand source too.
Open: an error from the push, a state to await, or moq-cli exiting after a time without an established subscription. An error on every push is wrong while the session reconnects (up to 60 s).
