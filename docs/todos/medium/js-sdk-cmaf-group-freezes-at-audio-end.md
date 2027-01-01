# [S] Play a CMAF recording in a PlaybackGroup to its end

Next: in the group branch of `LivePlayer.endPlayback` (`sdk/js/src/media/player/livePlayer.ts:1906`), which returns at once, call `cmafReview.playOut`, and test it with a recording whose audio ends before its video.

## Goal

A CMAF player in a `PlaybackGroup` plays its video to the end when the audio ends within the last 8 s or so (`REVIEW_BUFFER_AHEAD_SECONDS`). Today the picture freezes where the audio ends, because nothing ends the media stream.

## Plan

Open: whether the group's clock and its end still agree when one member plays out by itself.
