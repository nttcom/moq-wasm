# [S] Keep a CMAF recording playing until its appended groups have played

Next: wait for the queued appends, and for the element to play them, before `endPlayback` pauses (`sdk/js/src/media/player/cmafReview.ts`, `append`).

## Goal

A CMAF recording plays to its end. Today one shorter than about 8 s of buffer ahead pauses within its first fraction of a second with status `ended`: `append` reads `bufferedEnd` before the queued fragments are in the buffer, so every window is taken at once. Reproduced in headless Chromium with a fake session and a 12 s recording.
