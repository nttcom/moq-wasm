# [S] Play a CMAF recording past a gap in its video or audio

Next: reproduce with a recording whose camera or microphone was off for a while (`sdk/js/src/media/internal/mseSink.ts`, `endIfStalled`).

## Goal

The recording plays on past the gap with sound and reports `ended`. Today it can freeze at a gap already buffered, as nothing seeks over a hole.
With audio missing from 10 s to 20 s the picture plays on, but no audio is decoded after 10 s: the stream was ended to get past it.
