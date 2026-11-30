# [M] Seek through a broadcast that has no video track

Next: read where `SeekTimeline.groups` records groups in `sdk/js/js/src/media/player/livePlayer.ts` and `ReviewSession.groupWindow` (`reviewSession.ts:142`).

## Goal

`SeekTimeline.groups` records video groups only and `groupWindow` needs a played video track, so `seek`, `skip` and a VOD replay of an audio-only broadcast do nothing, and live it plays without rewind.
