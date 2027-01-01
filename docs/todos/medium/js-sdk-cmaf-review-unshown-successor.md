# [S] Close the sink on screen when the review that was to replace it shows no frame

Next: reproduce with three CMAF seeks, the second one opening but showing no frame (`sdk/js/src/media/player/pictureStage.ts`, `replace`).

## Goal

A suspected bug, found by reading. `replace` closes the sink on screen only in the new element's first frame callback. A seek before that frame leaves the sink open until its successor's element is reused, and there are three elements.
