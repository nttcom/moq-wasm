# [L] Make `client::Session::moqt_session` crate-private

Next: decide how the recorder's MoQ archive (`services/recorder/src/archive_receiver.rs`) reads a subscription through `client::Session`: it keeps each object's Publisher Priority, status and `ends_group`, each subgroup header and end, datagrams and subgroup streams at once, and the raw objects of a relative Joining FETCH, none of which `client::Subscription` or `client::Fetch` exposes.

## Goal

No crate outside `moqt` reaches the `moqt::Session` a `client::Session` wraps.
Today `services/sip-gateway/src/call/peer_audio.rs:135` and `tests/sip-gateway-e2e/src/main.rs:533` call `moqt_session()` to pass it to `BroadcastReader::run`.

## Plan

`CatalogReader::open` and `BroadcastReader::run` take a raw `moqt::Session` because the recorder and egress-gateway hold one; moving them alone would need a second `CatalogReader` for the recorder.
Order: the recorder (its live subscriptions, FETCH and replay map onto `client::Session` and an `EventHandler`; the archive waits on the decision above), then the readers (`SubscribeOptions` needs the NEW_GROUP_REQUEST parameter `BroadcastReader` sends) and egress-gateway, then `pub(crate)`.
