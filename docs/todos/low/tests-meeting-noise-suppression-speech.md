# [S] Check that noise suppression keeps speech

Next: extend the test `the meeting runs RNNoise on the microphone while it is ticked` in `tests/browser-e2e/specs/meeting/meeting-e2e.spec.ts` with a speech sample.

## Goal

The test fails when RNNoise silences speech. It only checks that the level drops for fan noise, which a worklet that mutes everything also passes.
