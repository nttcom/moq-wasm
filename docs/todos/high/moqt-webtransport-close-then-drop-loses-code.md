# [M] Keep a WebTransport session's close code when it is dropped right after the close

Next: `crates/moqt/src/modules/transport/webtransport/wt_send_stream.rs` `Drop` resets the draft-18 control stream before `web-transport-quinn` has sent the close capsule.

## Goal

A peer gets the code of a draft-18 WebTransport session that is dropped, or closed and dropped at once, inside or outside a runtime.
Today the peer closes it for a PROTOCOL_VIOLATION and reports no code: 3353 of 4000 drops and 3430 of 4000 close-then-drop under load.
