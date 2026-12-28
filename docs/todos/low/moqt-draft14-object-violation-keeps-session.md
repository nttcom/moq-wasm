# [S] Close a draft-14 session on an object that breaks a protocol rule

Next: close from the draft-14 readers in `crates/moqt/src/modules/moqt/version/draft14/objects.rs`, as draft-18's `DataStream::violation` does (`version/draft18/objects.rs`).

## Goal

An unknown Object Status, and like errors, end the session with PROTOCOL_VIOLATION (draft-14 §10.2.1.1, SHOULD). Today the read fails and the session stays open: in the SDK, and on the relay for a FETCH response (`fetch_ingest.rs`); only the relay's live streams close it.
Found by reading.
