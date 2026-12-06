# [M] Let a disposed LivePlayer stop waiting for a SUBSCRIBE already sent

Next: decide whether `LivePlayer.dispose` (`sdk/js/js/src/media/player/livePlayer.ts:448`) and `stop` stop waiting for the SUBSCRIBE in flight, unsubscribing it when its answer comes as `BroadcastCatalog.subscribe` does.

## Goal

`stop` and `dispose` send no SUBSCRIBE once called, but they queue behind the track change in flight, so one SUBSCRIBE that change already sent and the relay holds (a silent prefix publisher, `RENDEZVOUS_TIMEOUT`) still delays `dispose` and the `onRemove` of `watchBroadcasts` by up to 10 s.

## Plan

Open: not waiting runs the teardown beside that change, which then stores its late answer in `TrackSubscriptions` (`trackSubscriptions.ts:80`) or `TextTracks` after `unsubscribeAll` and touches `LocLive` and the stage after `dispose` released them.
