# [M] Let the SDKs ask `broadcast` for a source's track names instead of repeating its rules

Next: export the derived-name rules (`_audio`, `_cmaf`, `_timeline`, `chat`, the `audio` placeholder) from `crates/broadcast/src/broadcast.rs` as pure functions.

## Goal

`sdk/js/js/src/media/sourceNames.ts` and Python's `_implied_track_names` / `_claim_source_tracks` call one native rule instead of copying it, so a rename in `broadcast` cannot drift from them.
