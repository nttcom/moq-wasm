# [S] Judge an added audio track's first chunk against the real output latency

Next: read why `AudioPlayout.outputLatencyMs()` (`sdk/js/js/src/media/player/audioPlayout.ts:236`) returns 0 before the first `play`, as `AudioLane` calls it at `sdk/js/js/src/media/player/audioLane.ts:75`.

## Goal

The first chunk of `LivePlayer.addAudioTrack` (a translation, say) that arrives inside the output latency is dropped and counted in `droppedLate`, like every later chunk.
Today, with 40 ms output latency, a chunk 20 ms before its due time plays about 20 ms late, `droppedLate` stays 0, and `onFirstScheduled` reports the missed due time. A temporary unit test with the `FakeMediaEnvironment` of `addedAudioTrack.test.ts` showed this.
