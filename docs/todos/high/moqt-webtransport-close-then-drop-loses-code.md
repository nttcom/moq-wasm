# [M] Keep a WebTransport session's close code when it is dropped right after the close

Next: `crates/moqt/src/modules/transport/webtransport/wt_send_stream.rs:82` (`Drop`): keep the draft-18 control stream open, neither reset nor finished, until `web-transport-quinn` has sent the close capsule.

## Goal

A peer gets the code of a draft-18 WebTransport session that is dropped, or closed and dropped at once, inside or outside a runtime.
Today the peer sees the control stream end first, closes for a PROTOCOL_VIOLATION, and reports no code. Close-then-drop under load loses 871 of 1200 codes with the reset, 892 of 1200 when the stream is finished instead, and 0 of 800 when it is kept open.
