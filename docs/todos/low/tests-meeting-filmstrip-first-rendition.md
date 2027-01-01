# [S] Find why a filmstrip tile once started on the high rendition

Next: run `a member who starts the camera into a filmstrip tile plays on the low rendition from the first frame` (`tests/browser-e2e/specs/meeting/meeting-e2e.spec.ts:592`) repeatedly with a trace, until it fails.

## Goal

The tile's first decoded frame is always 320 px wide.
It failed once on `master` at 2a3726902a (run 52252290127, `meeting_e2e`): the widths were `[640, 320]`, so the tile played the high rendition first. The next 8 `master` runs passed; the cause was not looked into.

## Plan

Open: whether the player chose the high rendition before the tile had its size, or the test measured too early.
