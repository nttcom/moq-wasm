# [S] Re-encode draft-14 Immutable Extensions for draft-18 and draft-23

Next: write a relay test with a draft-14 publisher and a draft-23 subscriber around `services/relay/src/modules/data_plane/cache/cached_object.rs` `filterable_properties`.

## Goal

A draft-18 or draft-23 subscriber reads the Immutable Properties a draft-14 publisher sent. Today the bytes are forwarded in the draft-14 encoding (absolute types, not deltas), which only the relay's Range Filter matching accounts for.
