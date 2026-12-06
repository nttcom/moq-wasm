# [XS] Map the remaining stream read errors instead of `todo!`

Next: in `crates/moqt/src/modules/transport/quic/quic_receive_stream.rs:27` and `crates/moqt/src/modules/transport/webtransport/wt_receive_stream.rs:51`, replace `todo!` with a `ReadError` variant (or `Closed`) and a `DEBUG` log.

## Goal

A read error outside the mapped ones (quinn `ZeroRttRejected`, `IllegalOrderedRead`, or an unexpected `io::ErrorKind` from web-transport-quinn) ends the stream, not the process. Today it panics.
