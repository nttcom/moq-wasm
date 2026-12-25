# [S] Serve recording routes for app IDs that need URL escaping

Next: decide whether `crates/app-registry/src/app.rs` limits app IDs to URL-safe characters or the HTTP services decode path segments (`services/recorder/src/api_server.rs:149` splits the raw path).

## Goal

A registered app named `studio east` can open, read and replay its recordings: today `openRecording` sends `studio%20east`, the recorder looks up that encoded text and answers 404.
`services/console` and `services/bot-dispatcher` route `/apps/{app}/…` the same way, and so do `recorder bot`'s `/bot-recordings/{app}/{id}/…` calls (`services/recorder/src/recording_api.rs`, `OwnRecording::url`).
On a `gs://` store a bot cannot record such an app at all: `POST /bot-recordings` refuses an app that would put `%` or `+` into the recording's directory, which no storage token can be limited to.
