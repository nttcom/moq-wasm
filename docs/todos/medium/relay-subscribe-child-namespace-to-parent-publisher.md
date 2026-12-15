# [S] Stop sending a child-namespace SUBSCRIBE only to a parent-namespace publisher that never answers

Next: decide whether `Track::outlive_last_producer` (`services/relay/src/modules/directory/track.rs:401`) should keep a track whose publisher ended it for an upstream SUBSCRIBE in flight to a parent-namespace publisher.

## Goal

A subscriber hears PUBLISH_DONE as soon as the track's publisher ends it, even while a session that published a prefix of its namespace never answers. Today it waits for that SUBSCRIBE's 10 s timeout or the session's idle timeout; the phone hangup E2E failed on it (runs 46828662607, 49433288443) until it moved beside the media namespace.

## Plan

Open: is the parent-namespace publisher a legitimate target (draft-18 §9.5 prefix match) that should answer with an error, or should the relay prefer or wait for the exact-namespace publisher?
