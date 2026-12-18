# [M] Keep malformed or mismatched SRT handshakes from panicking the SRT listener

Next: reproduce in `services/ingest-gateway/src/listen/srt.rs` tests with `call(address, "#!::r=anon/x,m=publish", Some((16, KEY_SECRET)))`, then a plain `call` that times out.

## Goal

srt-protocol 0.4.4 panics inside srt-tokio's listener task on handshakes a caller controls:

| Site | Panic | Reached by |
| --- | --- | --- |
| `protocol/pending_connection/hsv5.rs:94` | `unimplemented!("expected no secrets")` | An encrypting caller on a stream the gateway accepts without a passphrase (no stream key) |
| `protocol/pending_connection/hsv5.rs:88` | `unimplemented!("Expected kmreq")` | A caller with a known `keyId` whose handshake carries a KM refresh-response extension instead of a request |
| `packet/control/mod.rs:635` | `unimplemented!("Implement other kinds")` | Any caller whose handshake carries a config extension other than the stream ID, such as libsrt's congestion (`transtype=file`) or packet filter (inferred from the source) |

The listener then answers no caller. `run_srt_listener` returns an error once srt-tokio stops yielding callers, so the process exits and Kubernetes restarts the Pod: each panic costs a restart, and a caller repeating it keeps SRT down.

## Plan

The gateway cannot guard it: `ConnectionRequest::key_size` is `Unspecified` for libsrt callers on the default `pbkeylen` even when they encrypt, and `ConnectionRequest` does not expose the handshake extensions the other two depend on. Make srt-protocol reject (`CoreRejectReason::Unsecure`, `BadSecret`, or `Rogue`) instead of panicking, through an upstream PR or a `[patch.crates-io]` fork. The key size mismatch panic at line 72 is guarded already: the listener takes the caller's key size.
