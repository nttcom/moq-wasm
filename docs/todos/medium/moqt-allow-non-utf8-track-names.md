# [L] Accept arbitrary byte sequences in Track Namespace and Track Name

Next: inspect `utf8` at `crates/moqt/src/modules/extensions/name_reader.rs:46` and map which `moqt` control-message structs and public APIs store Track Namespace fields and Track Name as `String`.

## Goal

Peers sending non-UTF-8 Track Namespace fields or Track Names are handled by exact byte comparison instead of having their session closed with `PROTOCOL_VIOLATION`.
Both draft-14 §2.4.1 and draft-18 §2.4.1 leave Track Namespace fields and Track Name unconstrained to any encoding, but `name_reader::utf8` rejects non-UTF-8 bytes in both codecs (`control_messages/util.rs:25,45`, `version/draft18/codec.rs:279,312`).

## Plan

Breaking for `moqt`'s public API and every caller (`relay`, `broadcast`, SDKs), which currently pass `String` / `Vec<String>` and join namespaces with `/`.
Open: represent wire names as `Bytes` / `Vec<Bytes>` throughout `moqt` with UTF-8 convenience wrappers for application callers, or introduce a dedicated `TrackNamespace` / `TrackName` newtype.
