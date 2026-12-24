# [M] Stop `Broadcast::close` and `end_track` waiting forever on an unanswered PUBLISH

Next: decide how long a close waits for an unanswered PUBLISH, then apply it where `SourceEnding::end` withdraws once (`crates/broadcast/src/media_source.rs:385`).

## Goal

`close` returns when the relay leaves a PUBLISH unanswered. A close called right after `push_audio`, against a `FakeRelay` holding that PUBLISH, had not returned after 10 s on draft-14 and draft-18, since the writer sends it after the withdrawal.
`end_track` also waits, on `publishing` held by another track's PUBLISH (`crates/moqt/src/modules/moqt/domains/original_publisher.rs:1057`), and `close` ends sources one at a time (`crates/broadcast/src/broadcast.rs:217`), so one hang delays the next source.

## Plan

Open: a deadline for the close, or sending no track that was not yet published when it started. Withdrawing those too would drop queued media with a relay that answers, which `closing_ends_a_source_s_tracks_after_the_media_queued_before` rules out.
