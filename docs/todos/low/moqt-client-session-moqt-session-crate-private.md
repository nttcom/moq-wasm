# [L] Make `client::Session::moqt_session` crate-private

Next: move the recorder onto `client::Session`; it reads the raw session's events itself (`services/recorder/src/room_recording.rs:220`, `services/recorder/src/replay.rs:200`) and subscribes and fetches through `subscriber()` (`services/recorder/src/relay.rs:98-152`).

## Goal

No crate outside `moqt` reaches the `moqt::Session` a `client::Session` wraps.
Today `broadcast::ConnectedRelay::new` (`crates/broadcast/src/relay_connection.rs:192`), `services/sip-gateway/src/call/peer_audio.rs:135` and `tests/sip-gateway-e2e/src/main.rs:533` call `moqt_session()`.

## Plan

`CatalogReader::open` and `BroadcastReader::run` take a raw `moqt::Session` because the recorder and egress-gateway hold one; moving them alone would need a second `CatalogReader` for the recorder.
Order: recorder, then the readers and egress-gateway, then `client::Session` methods for what `ConnectedRelay` still takes from the raw session (`transport_stats`, `connection_generation`/`moved_past`, PUBLISH of an `OriginalPublisher` track; PUBLISH_NAMESPACE can use `announce`), then `pub(crate)`.
