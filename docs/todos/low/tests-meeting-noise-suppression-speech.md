# [S] Check that noise suppression keeps speech

Next: extend the fan noise test at `tests/browser-e2e/specs/meeting/meeting-e2e.spec.ts:1010` with a speech sample.

## Goal

The test fails when RNNoise silences speech. It only checks that the level drops for fan noise, which a worklet that mutes everything also passes.
