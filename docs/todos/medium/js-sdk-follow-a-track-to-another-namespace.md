# [S] Resubscribe a track when a catalog update moves it to another namespace

Next: compare the namespace too in `replaceTracks` (`sdk/js/src/media/player/livePlayer.ts:1261`) and `followMediaTimeline` (`sdk/js/src/media/player/seekTimeline.ts:54`), which compare names only.

## Goal

Live playback, rewind and the media timeline read a track from the namespace the newest catalog names. Today the live SUBSCRIBE stays on the old namespace while a rewind asks the new one for the old group IDs, finds no cached objects, and returns to live (seen in Chromium against a relay).
