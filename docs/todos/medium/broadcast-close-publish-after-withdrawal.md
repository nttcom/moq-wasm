# [S] Stop `Broadcast::close` waiting forever on a PUBLISH sent after the withdrawal

Next: decide how long a close waits for an unanswered PUBLISH, then apply it where `SourceEnding::end` withdraws once (`crates/broadcast/src/media_source.rs:385`).

## Goal

`close` returns when the relay leaves a PUBLISH unanswered. A close called right after `push_audio`, against a `FakeRelay` holding that PUBLISH, had not returned after 10 s on draft-14 and draft-18, since the writer sends it after the withdrawal.

## Plan

Open: a deadline for the close, or sending no track that was not yet published when it started. Withdrawing those too would drop queued media with a relay that answers, which `closing_ends_a_source_s_tracks_after_the_media_queued_before` rules out.
