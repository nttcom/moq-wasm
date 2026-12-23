# [S] Rewind a track that the catalog lists in another namespace

Next: use `catalogTrackNamespace` (`sdk/js/src/media/catalog.ts:188`) for the FETCH in `sdk/js/src/media/player/reviewFetch.ts:42` and the TRACK_STATUS in `sdk/js/src/media/player/reviewSession.ts:225`.

## Goal

Rewinding `LivePlayer` works for a catalog track with its own `namespace`, such as the source video in a `live-translate` catalog (`examples/rust/live-translate/src/translated_catalog.rs:91`). Live SUBSCRIBE already uses that namespace (`trackSubscriptions.ts:91`), but both review requests use the catalog's, where nobody publishes the track. Found by reading; not reproduced.
