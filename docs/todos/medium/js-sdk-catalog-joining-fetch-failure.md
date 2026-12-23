# [S] Surface a failed catalog joining FETCH

Next: pass `onCurrentGroupMissing` to the catalog's `TextTracks.subscribe` call in `sdk/js/src/media/player/broadcastCatalog.ts:142`.

## Goal

`BroadcastCatalog` also uses `subscribeCurrentGroup`, so when the catalog's joining FETCH fails, `start()` resolves and `catalogStatus` stays `catalogNotLoaded`. Seen by reading `send_fetched_group` in `crates/moqt/src/modules/moqt/domains/track_reader.rs:267`; not reproduced.
