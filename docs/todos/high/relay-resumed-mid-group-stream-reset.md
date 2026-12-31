# [M] End a resumed mid-group stream with a FIN, not as aborted

Next: test a viewer that resumes when the new upstream header is read before the old stream's reset, then look at `covers_earliest_object` in `close_subgroup` (`services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs:308`).

## Goal

A viewer gets every object after a resume. An upstream stream that starts in the middle of a group is taken as aborted, and the downstream reset can overtake the last object: 21 of 2400 runs on master during review (not re-run here).
That order alone decides: with the old reset read first, the viewer gets a FIN (reproduced 2026-12-31).

## Plan

A FIN is right only if the IDs in between were left out for the relay's own pause. A publisher that lost them looks the same, so check that the relay paused upstream.
