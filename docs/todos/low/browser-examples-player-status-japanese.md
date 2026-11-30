# [M] Show the examples' player status lines in Japanese

Next: build the live-viewer status lines from `state.playbackStatus.state` and its fields instead of `.text` (`examples/browser/examples/live-viewer/main.ts:140`).

## Goal

The player status lines (Playing, Reviewing, Catalog loaded, Rewound, `formatLiveStats`) in live-viewer, media, onvif, meeting and recording-player read in Japanese like the rest of the page.
The JS SDK keeps its English `.text`; the E2E assertions on these lines move to the Japanese text or a `data-state`.
