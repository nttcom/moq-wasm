# [S] Keep a `PlaybackGroup` ended until a joining player's range is known

Next: decide how `clearEnd` treats a player without a range at `sdk/js/src/media/player/playbackGroup.ts:107`.

## Goal

One `play()` restarts an ended group. Today a player added while its media timeline loads clears `ended`. If its range turns out to be over already, the next `play()` advances up to 250 ms and ends again, and only a second `play()` starts from the beginning.
