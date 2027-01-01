# [XS] Refuse a `retentionMs` that is not a duration

Next: return an error from `retention` in `sdk/js/wasm/session.rs:1010` instead of calling `Duration::from_secs_f64` on any number.

## Goal

`publishTrack` with a negative, NaN or infinite `retentionMs` rejects with a message. Today `from_secs_f64` panics, which aborts the wasm module for every session on the page. Found by reading; not reproduced.
