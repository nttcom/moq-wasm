# [S] Stop a disposed LivePlayer from subscribing the rest of the catalog it applies

Next: in `LivePlayer.applyCatalog` (`sdk/js/js/src/media/player/livePlayer.ts:1015`), send no further SUBSCRIBE once `dispose` or `stop` has been called.

## Goal

`dispose` waits behind the catalog being applied, which still sends its media timeline, video and audio SUBSCRIBEs one by one, so each SUBSCRIBE the relay holds (a silent prefix publisher, `RENDEZVOUS_TIMEOUT`) delays `dispose` and the `onRemove` of `watchBroadcasts` by up to 10 s.
On 2026-12-02 a local repro sent the audio SUBSCRIBE right after `dispose` and removed the broadcast 10.1 s after its publisher left; a CI E2E run waited for two (20 s).

## Plan

Open: whether `dispose` also stops waiting for a SUBSCRIBE already sent, unsubscribing it when its answer comes as `BroadcastCatalog.subscribe` does.
