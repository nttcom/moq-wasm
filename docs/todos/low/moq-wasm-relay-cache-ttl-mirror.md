# [M] Learn the relay's cache retention instead of hardcoding 60 s in the player

Next: check whether draft-18 gives a subscriber a track's cache duration (e.g. `MAX_CACHE_DURATION`) before choosing a source.

## Goal

`RELAY_CACHE_TTL_MICROS` (`sdk/js/js/src/media/player/streamConventions.ts`) and the 60 s in `crates/broadcast/src/relay_connection.rs` follow the relay's `RELAY_CACHE_TTL_SECS` instead of copying its default, so a relay with another TTL does not mislead review playback.
