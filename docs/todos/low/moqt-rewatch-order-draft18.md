# [S] Order a re-watch after UNSUBSCRIBE_NAMESPACE on draft-18

Next: check whether draft-18 lets the relay process a SUBSCRIBE_NAMESPACE before an UNSUBSCRIBE_NAMESPACE of the same prefix sent first on another stream.

## Goal

Watching a prefix right after closing or dropping its watch never loses the new watch on draft-18; on draft-14 the client already waits for the unsubscribe before sending (one control stream).
Also add tests for `watch_tracks` and `follow_track`, which share the wait but have none.
