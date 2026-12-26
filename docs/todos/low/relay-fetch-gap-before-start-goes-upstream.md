# [XS] Ignore gaps before a FETCH's Start Location when deciding to wait

Next: in `serves_after_in_flight_wait` (`services/relay/src/modules/data_plane/cache/track_cache.rs:906`), look up the first group from the start object, not from object 0.

## Goal

A FETCH the cache can serve by waiting for live objects is not sent upstream. Today an unknown object of the start group before the Start Location makes the relay ask a publisher.
Found by reading.

## Plan

Open: `docs/architecture/relay/architecture.md` says object 0 of every group must be known; change it with the code.
