# [S] Release forwarded PUBLISHes when the drain starts

Next: send `SessionEvent::ReleaseUnwatchedPublishes` to relay sessions too, at `services/relay/src/relay_server/drain.rs:88`.

## Goal

A draining relay unsubscribes a track nobody there watches, also when a relay forwarded its `PUBLISH` before the drain.
At the drain start `ReleaseUnwatchedPublishes` goes to client sessions only, so the track keeps feeding the draining relay until the relay exits.

## Plan

`relay_handover.qnt` drains client sessions only (`action drain`): change it with the code and add an instance where a relay forwards a `PUBLISH` before the drain.
