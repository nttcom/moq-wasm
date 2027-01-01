# [M] End a resumed mid-group stream with a FIN, not as aborted

Next: find what lets the relay tell IDs left out for its own pause from lost ones, then look at `covers_earliest_object` in `close_subgroup` (`services/relay/src/modules/data_plane/cache/track_cache/open_subgroup.rs:416`).

## Goal

A viewer gets every object after a resume. An upstream stream that starts mid-group is taken as aborted, and the downstream reset can overtake the last object (21 of 2400 runs on master during review, not re-run).

## Plan

Taking a stream that starts after the relay's pause as a takeover does not work: a stream reset before its header arrives leaves the relay the same input, and the FIN would cover its objects.
