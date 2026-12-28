# [S] Keep the relay build out of the browser E2E start limit

Next: in `startRelayAndPage` (`tests/browser-e2e/relay-dev.mjs:42`), build the relay with the build helper of `tests/browser-e2e/helpers.mjs:27` before it starts, so that the 180 s limit covers only the start.

## Goal

A slow CI runner does not fail a browser E2E job while it still compiles the relay. On 2026-12-28 `camera_detection` failed that way in one run and passed on the same code in another.

## Plan

`run-live-viewer-e2e.mjs:96` waits for the ingest gateway with the same limit: check it too. Raising the limit would only hide a relay that hangs at start.
