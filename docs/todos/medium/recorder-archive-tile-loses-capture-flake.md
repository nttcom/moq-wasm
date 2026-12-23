# [S] Find why a recording-player tile stops reporting its position in the archive E2E

Next: reproduce the poll at `tests/browser-e2e/specs/live-viewer/recorder-archive-e2e.spec.ts:261` and log which tile loses `data-capture-us` and its `inRange`.

## Goal

"records participants, screen share, chat and transcript" failed once on `master` (`3339920b9`, 2026-12-23): a camera tile that had shown 14740600 us read `NaN` for 5 s instead of moving on 0.5 s.
Not reproduced yet. One guess is that the recording of that participant ends within the 0.5 s; confirm it before changing the test.
