# [S] Do not rely on End of Group status objects for CMAF players

Next: decide in `crates/broadcast/src/track_publisher.rs:128` whether `end_audio_group` should also end the `_cmaf` sibling: CMAF players ignore status objects and keep waiting for another fragment.

## Goal

A CMAF audio player sees the media group boundary the LOC player sees. Today `end_audio_group` ends `<audio>_cmaf` with an End of Group status object, which CMAF players ignore.
