# [S] Show a CMAF review whose audio starts long after its position

Next: reproduce with a recording whose microphone came on a minute in (`sdk/js/src/media/player/cmafReview.ts`, `append`).

## Goal

The picture plays although the track listed as audio has nothing yet. Today the element, which has an audio buffer, never starts: once 8 s were held before the last window appended (two windows of the usual length), the review takes no more.

## Plan

Open question: start without the audio buffer (`addSourceBuffer` fails once playing), or seek to where the audio starts.
