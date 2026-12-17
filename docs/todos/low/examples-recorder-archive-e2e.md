# [S] Fix the recorder archive E2E and run it in CI

Next: run `examples/browser/tests/recorder-archive-e2e.spec.ts` and replace the `video_timeline` names (lines 53, 64, 78, 193, 200) with the track names the recording's catalog carries.

## Goal

The spec passes again, including the `data-capture-us` seeks that check the recording player's shown frame, and a CI job runs it so it cannot break silently.
On 2026-12-17 it failed at the track-name checks because the recording publishes `camera_timeline`; no workflow or `tests/` runner starts it.
