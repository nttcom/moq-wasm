# [S] Send a live datagram once when a duplicate follows its eviction

Next: in `TrackCache::insert_copy` (`services/relay/src/modules/data_plane/cache/track_cache.rs:403`), tell a duplicate of an evicted datagram from a first copy.

## Goal

With two publishers of a track, a live copy that arrives after the relay evicted the first one takes a new arrival number, so live subscribers of the open group get the datagram twice (reproduced by the property in `datagram_sequences.rs`, which now skips this order).

## Plan

Keep the Object IDs that took an arrival number for as long as the group's run record lives; bound that memory.

## What was tried

Both dropped (2027-01-01): the cache's received history lost a copy evicted before delivery; a per-subscription memory of sent IDs delivered nothing
from a replacement publisher restarting its IDs beside the old one, and took about 2.1 MB per subscription outside the cache cap.
A duplicate costs little: a draft-18 receiver can discard it by Group and Object ID.
