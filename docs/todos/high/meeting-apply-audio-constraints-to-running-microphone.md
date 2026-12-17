# [XS] Apply new audio constraints to a running microphone in the meeting example

Next: stop the microphone before `publisher.startAudio` in `applyCaptureSettings` (`examples/browser/examples/meeting/src/hooks/useMeetingMedia.ts:341`), as the camera branch above it does.

## Goal

Applying changed echo cancellation, noise suppression or gain control while the microphone is on captures it again with them.
Today nothing changes: `startAudio` returns early while a microphone runs (`examples/browser/examples/meeting/src/media/mediaPublisher.ts:157`). Found by reading, not reproduced.
