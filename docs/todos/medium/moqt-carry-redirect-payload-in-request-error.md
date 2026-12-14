# [M] Carry the draft-18 `Redirect` structure in `REQUEST_ERROR`

Next: design how `RequestErrorCode::Redirect` (`crates/moqt/src/modules/moqt/control_plane/error_codes.rs:37`) or `RequestFailure` carries `Connect URI`, `Track Namespace`, and `Track Name` (draft-18 §10.6.1), then wire it through `decode_request_error` and `encode_request_error` (`crates/moqt/src/modules/moqt/version/draft18/messages.rs:1093-1121`).

## Goal

Sending `RequestErrorCode::Redirect` on draft-18 emits `REDIRECT (0x34)` with its `Redirect` structure instead of silently rewriting it to `InternalError`, and receiving `REDIRECT` exposes the target URI and Full Track Name to the caller.
Also enforce draft-18 §10.6.1 on decode: close with `PROTOCOL_VIOLATION` when a server receives a non-zero `Connect URI` or a namespace-scoped request receives a non-empty `Track Name`.

## Plan

Open: keep `RequestErrorCode` `Copy` and pass redirect details on a separate response/error type (leaving draft-14 mapping to `InternalError`), or move redirect fields onto the error enum.
