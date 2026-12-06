# [S] Keep `waitForPublisher` from following the tracks of a watch that replaced it

Next: check the watch generation again inside the queued change `followGivenTracks` makes, not only before it (`sdk/js/js/src/media/player/livePlayer.ts:492`).

## Goal

A `stop()` and `start(tracks)` made while `waitForPublisher` is between its generation check and `followGivenTracks` leave one retry loop, for the new watch only.
Today the old loop reads `givenTracks` after the check, so it can apply the new watch's tracks a second time beside the loop the new `start` began. Found by reading on 2026-12-07; not reproduced.
