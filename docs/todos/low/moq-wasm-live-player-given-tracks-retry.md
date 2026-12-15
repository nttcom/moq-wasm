# [S] Retry given tracks whose SUBSCRIBE fails with TrackDoesNotExist

Next: let `TrackDoesNotExist` from `resubscribe` reach `followGivenTracks` instead of the warning in `subscribeReplacedTracks` (`sdk/js/js/src/media/player/livePlayer.ts:1086`).

## Goal

`LivePlayer.start(session, namespace, tracks)` made before the publisher publishes those tracks subscribes once they appear, through `waitForPublisher`.
Today `subscribeReplacedTracks` logs every `resubscribe` failure as a warning, so `followGivenTracks` only sees `TrackDoesNotExist` from the decoder check and the retry never starts. Found by reading on 2026-12-15; not reproduced.
