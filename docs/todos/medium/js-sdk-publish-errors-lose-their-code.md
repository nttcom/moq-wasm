# [S] Keep the request error code when publishing fails

Next: map the error of `publish_track` in `sdk/js/wasm/session.rs:424` with `request_error` when it is a `RequestError`, as `subscribe` does at line 218.

## Goal

An application can branch on `error.code` when `publishTrack` or `createBroadcast` is refused. Both pass the error through `anyhow_error`, which keeps only the message (also `sdk/js/wasm/media_broadcast.rs:102`).
