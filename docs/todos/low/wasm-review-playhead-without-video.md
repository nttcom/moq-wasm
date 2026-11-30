# [S] Move the review playhead through a window without video

Next: read `noteReviewFrameShown` in `sdk/js/js/src/media/player/livePlayer.ts:1556`.

## Goal

The review playhead moves only as LOC video frames are shown, so while a window whose camera was off plays its sound the seek bar stands still and `skip` starts from the last frame shown.
