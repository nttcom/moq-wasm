# [S] Play a CMAF recording past a gap in its video or audio

Next: reproduce with a recording whose camera or microphone was off for a while (`sdk/js/src/media/internal/mseSink.ts`, `endIfStalled`).

## Goal

The recording plays on past the gap with sound and reports `ended`. A hole of 40 ms in the audio or 160 ms in the video is enough to stop it, as nothing seeks over a hole.
With a 100 ms hole at 25 s of 30 s it plays to 24.9 s and freezes without `ended`, because `CmafReview.playOut` waits for an element that never ends. Before that wait it stopped at 14.2 s with `ended`.
With audio missing from 10 s to 20 s the picture plays on, but no audio is decoded after 10 s: the stream was ended to get past it.
