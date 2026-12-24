# [M] Hold a `PlaybackGroup`'s position until its CMAF players show a frame

Next: find the MSE event that means the first frame is shown, for the release at `sdk/js/src/media/player/livePlayer.ts:1030`.

## Goal

A group of CMAF players starts from the position it was asked for, as a group of LOC players does. Today `playReview` releases `ReviewClock` at once for CMAF, so the position moves on while they load.
