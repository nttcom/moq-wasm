# [S] Drop a pending rendition switch when the catalog removes its target

Next: reproduce with a catalog update that unlists the rendition switched to (`sdk/js/src/media/player/livePlayer.ts`, `resubscribe`).

## Goal

A suspected bug, found by reading. `replaceTracks` then selects the rendition still playing, `resubscribe` returns early for it, and the switch stays pending: its target can take over while `selectedVideoTrack` names the old one.
