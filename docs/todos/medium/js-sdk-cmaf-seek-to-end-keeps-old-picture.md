# [XS] Show the last frame on a seek to the exact end of a CMAF recording

Next: reproduce with `seek` to the recording's duration (`sdk/js/src/media/player/pictureStage.ts`, `replace`).

## Goal

The last frame is shown. Today the player reports `ended` but keeps the old picture: the element starts at its end, presents no frame, and `replace` swaps it in only on a frame.
