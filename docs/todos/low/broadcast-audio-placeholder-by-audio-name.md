# [S] Offer the audio placeholder only when the source's audio track is named `audio`

Next: carry the source's audio track name in `VideoTrackInfo` and test it in `audio_placeholder` (`crates/broadcast/src/broadcast.rs`).

## Goal

A source with the default `video` and another audio name (`mic`, or JS's `<name>_audio`) puts no never-written `audio` track in its catalog.
Today `audio_placeholder` looks only at whether the source has audio; Python's `_implied_track_names` mirrors the same rule.
