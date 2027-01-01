# [S] Tell started followers when a late one holds the `ReviewClock` again

Next: decide whether `hold` is refused once the clock started, rather than once the anchor fell due (`sdk/js/src/media/player/reviewClock.ts`, `hold`).

## Goal

The players of a `PlaybackGroup` start together. Today one that joins within the 150 ms lead after the others released the clock holds it again, and those already started play on while the position stands still. Seen in headless Chromium with CMAF players.
