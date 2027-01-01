# [S] Close a replaced MediaSource once

Next: reproduce with a burst of CMAF seeks (`sdk/js/src/media/player/pictureStage.ts`, `replace`).

## Goal

A suspected bug: a hidden predecessor is closed at once and again in `swap`. By then another review may have taken its element, whose `MseSink.open` then never resolves, as `sourceopen` does not fire.
