# [S] Keep the selected video right when a pending rendition switch is replaced

Next: `resubscribe` reverts the selection after it read the track to subscribe (`sdk/js/src/media/player/livePlayer.ts:1423`), and `setDeliveryTimeout` unsubscribes with the switch still pending (`:707`).

## Goal

The player's state names the rendition it plays. `selectVideoTrack` to another `altGroup` rendition, then `setDeliveryTimeout` before its first object: the new one is subscribed, `selectedVideoTrack` says the old one.

## Plan

Give up the switch without reverting the selection in `resubscribe`, and before `setDeliveryTimeout` unsubscribes, so a hand-over cannot keep the subscription with the old timeout.
