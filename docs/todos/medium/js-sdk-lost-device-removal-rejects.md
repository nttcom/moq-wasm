# [XS] Handle a failed track removal after a capture device is lost

Next: add a `localBroadcast.test.ts` case whose `removeTrack` rejects as the track ends (`sdk/js/src/media/localBroadcast.ts`, `trackEnded`).

## Goal

The failure reaches `onError`. Today `trackEnded` is started with `void`, so a rejecting `removeTrack` or `removeSource` is an unhandled rejection and the listeners are not told.
