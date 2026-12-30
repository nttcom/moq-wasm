# [S] Accept a Track Alias reused after its subscription ended

Next: write a failing test where PUBLISH_DONE ends track A and a SUBSCRIBE_OK gives its alias to track B, then change the check at `crates/moqt/src/modules/moqt/domains/connection.rs:309`.

## Goal

The session stays open. Today the ended subscription keeps its receiver until its Stream Count streams arrive or 10 s pass, and an alias reused in that time closes the session with DUPLICATE_TRACK_ALIAS. draft-14 §9.8 and draft-18 §11.1 require that only for a different track with an active subscription.
Found by reading.

## Plan

Open question: where late streams of track A go once the alias belongs to track B, since a stream names only the alias.
