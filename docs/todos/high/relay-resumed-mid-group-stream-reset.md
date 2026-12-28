# [M] End a resumed mid-group stream with a FIN, not as aborted

Next: force the order in a test, then look at `covers_earliest_object` in `close_subgroup` (`services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs:308`).

## Goal

A viewer gets every object after a resume. An upstream stream that starts in the middle of a group is taken as aborted, and the downstream reset can overtake the last object: 21 of 2400 runs on master during review (not re-run here).
The cause is read, not traced.
