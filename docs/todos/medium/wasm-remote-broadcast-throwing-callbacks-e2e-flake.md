# [S] Fix the flaky throwing-callbacks remote-broadcast E2E

Next: reproduce the stall on the machine where it failed, logging `heard.liveFrames` at `before` and the time each catalog arrives, to see whether the player had started and whether the audio was listed late.

## Goal

The test passes every run. On a loaded macOS machine, `after.heard.liveFrames` sometimes does not grow within `DELIVERY_WAIT_MS` (1.5 s) at `examples/browser/tests/remote-broadcast-e2e.spec.ts:176`.

## Findings

- Not reproduced on Linux (8 vCPU, `stress-ng --cpu 4` and `--cpu 8`, 40 runs each): `before.heard.liveFrames` was always 2 or more, so the player had started before the window.
- A stall of the same shape (frames stop for over 1.5 s once the player shows about 37 frames) appears when the publisher holds its audio chunks back 3 s and then sends them with their stale timestamps. Dropping them instead, so the late audio has fresh timestamps, does not stall.

## Plan

Open: does the player hold video back when an audio track joins with timestamps behind its playhead, or does the test only measure before the player's first frame?
