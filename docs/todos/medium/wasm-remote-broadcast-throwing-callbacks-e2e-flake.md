# [S] Fix the flaky throwing-callbacks remote-broadcast E2E

Next: rerun `examples/browser/tests/remote-broadcast-e2e.spec.ts:176` with `--repeat-each=8` and read the catalog log of a run where `camera_low` shows up as a source.

## Goal

The test passes every run. It failed 1 of 8 on master's wasm build, in two ways: `heard.events` is `['add camera_low', 'add camera', 'remove camera_low']` (a rendition track briefly counted as its own source), or `after.heard.liveFrames` does not grow within `DELIVERY_WAIT_MS` (1.5 s) on a loaded machine.

## Plan

Open: is the `camera_low` source a real `watchBroadcasts` bug (catalog read before the rendition's `altGroup` is known) or only a test race?
