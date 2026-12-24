# [S] Send a live datagram once when a duplicate follows its eviction

Next: in `TrackCache::insert_copy` (`services/relay/src/modules/data_plane/cache/track_cache.rs:351`), tell a duplicate of an evicted datagram from a first copy.

## Goal

With two publishers of a track, a live copy that arrives after the relay evicted the first one takes a new arrival number, so live subscribers of the open group get the datagram twice (reproduced by the property in `datagram_sequences.rs`, which now skips this order).

## Plan

Keep the Object IDs that took an arrival number for as long as the group's run record lives; bound that memory.
