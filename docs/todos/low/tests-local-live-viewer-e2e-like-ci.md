# [XS] Run every live-viewer spec locally, on any web port

Next: add `recorder-archive-e2e`, `playback-group-e2e` and `live-viewer-vod-e2e` to the default list in `tests/browser-e2e/run-live-viewer-e2e.mjs:31`.

## Goal

- `make browser-e2e-live-viewer` runs what CI runs (`.github/workflows/e2e.yml:532`). Today it passes without those three specs.
- The recorder specs also work with `MEDIA_E2E_WEB_PORT`, which `tests/README.md` offers. The recorder allows only `http://127.0.0.1:4173` (`tests/browser-e2e/recorder-e2e-arrange.ts:159`), so the browser refuses its answers on another port.
