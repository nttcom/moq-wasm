# moqt and SDK ideas

Paths are relative to `crates/moqt/src/modules/moqt/` unless they start with a top-level directory.

## One function for the error code an SDK shows

- **Now**: `sdk/python/src/errors.rs` and `sdk/js/wasm/request_error_code.rs` each define `DUPLICATE_SUBSCRIPTION = 0x19`, with the same match around `request_error_code_to_wire`. `version/draft18/error_codes.rs` already has the number.
- **Cost**: the next code that draft-14 lacks must be added in both SDKs, or they report different numbers.
- **Cleaner**: one function in `moqt::wire` gives the code an application sees: the draft-14 one, or draft-18's where draft-14 has none.
- **Size and risk**: XS. No behaviour changes.

## A typed error from Broadcast::publish_track

- **Now**: `Broadcast::publish_track` (`crates/broadcast/src/broadcast.rs`) returns `anyhow::Result`, although `moqt::client::Session::publish_track` fails with `PublishTrackError`. `sdk/python/src/media_broadcast.rs` and the browser SDK's wasm crate downcast to get it back, and `sdk/rust/src/media/local_broadcast.rs` passes the `anyhow` error through.
- **Cost**: a `context` or a wrapper added in between breaks a downcast without a compile error, and a Rust application has to downcast too.
- **Cleaner**: a `#[non_exhaustive]` enum in `broadcast` with the refusals and one variant for the rest.
- **Size and risk**: S. It breaks the signature in the Rust SDK.

## TransportSendError from every transport call

- **Now**: `open_uni` and `send_datagram` of the connection trait (`crates/moqt/src/modules/transport/transport_connection.rs`) return `anyhow::Result`. The QUIC, WebTransport and qmux connections each build `TransportSendError::ConnectionLost` in `send_datagram`, the browser one does not, and `open_uni` marks nothing. `StreamDataSenderFactory::next` then reports every failed open as a lost connection.
- **Cost**: callers treat "the subscriber left" and "a fault" differently, and the answer depends on which transport remembered the mark. Chromium also refuses an open on a healthy connection, as a comment there says.
- **Cleaner**: both methods return `Result<_, TransportSendError>`, so each transport must classify its errors.
- **Size and risk**: M. Four transports. What each library reports for an open on a lost connection needs a test.

## One owner of a track's open groups

- **Now**: `StreamLedger` (`crates/broadcast/src/stream_ledger.rs`) rebuilds which group each track has open from the `WriteOutcome` of every write, and counts `finishes` only to handle a finish that overtakes a write. `OriginalPublisher` in `moqt` already knows its outlets and its open group. The ledger also keeps the bytes and send times that `Broadcast::streams()` reports.
- **Cost**: two records of one fact, kept equal by hand. #3325 fixed a bug in this copy.
- **Cleaner**: `OriginalPublisher` answers "is a stream still open on this connection", and the ledger keeps only the statistics for `streams()`.
- **Size and risk**: M. The ledger decides when a relay connection may be dropped, so the question must be answered per connection.

## Typed keys for pending releases in the Python SDK

- **Now**: `Session` (`sdk/python/python/moq_wasm/_session.py`) keeps `_releases`, a dict from task to a tagged tuple: a subscription, a prefix, a namespace or a published track. Lookups scan all of it, and `_released_tracks` compares the first two elements.
- **Cost**: the meaning of a position in a tuple is known only to the function that built it, and a type checker does not help.
- **Cleaner**: one frozen dataclass per kind, and a dict from key to task.
- **Size and risk**: S. Two releases of one key at the same time need a rule.

## Settle a Request ID in one place

- **Now**: `accept_request` (`version/draft18/request_streams/incoming.rs`) calls `mark_settled` before each return that refuses the request, and `deliver_request` and the REQUEST_UPDATE path call it too.
- **Cost**: a path that forgets it makes a later Joining FETCH wait for the whole response timeout before it is answered.
- **Cleaner**: a guard made when the Request ID is read settles it on drop, or `accept_request` returns an outcome that its one caller settles.
- **Size and risk**: S. With a guard, the delivered path must settle only after the request is recorded.

## One record of the namespaces the peer announced

- **Now**: what the peer announced is recorded three times, each with Request IDs: `AnnouncedNamespaces` (`domains/namespace_watchers.rs`) for the watchers, `PeerNamespaces` (`domains/connection/peer_namespaces.rs`) per connection, which the migration after a GOAWAY reads, and a second `AnnouncedNamespaces` (`version/draft18/announced_namespaces.rs`) for the NAMESPACE messages of a namespace subscription.
- **Cost**: each has its own rule for when a namespace stops being announced, and a fix to one is not a fix to the others. One record holds the wire ID where the application was given the logical one (`docs/todos/medium/moqt-namespace-done-request-id-after-goaway.md`).
- **Cleaner**: every connection records each announcement once, with its logical Request ID, and the watchers and the migration read that record.
- **Size and risk**: M. Draft-14 ends an announcement by namespace, not by Request ID, so the record needs both lookups. Whether the three rules can be one is *unverified*.

## One shape for a request that is not answered yet

- **Now**: `Publisher::announce` (`domains/publisher.rs`) records a PUBLISH_NAMESPACE before it sends it and discards the record when the send fails or is cancelled (`UnsentRecord`). `publish_answered` in the same file instead notes an unanswered PUBLISH, only on a session that follows a GOAWAY, and records the subscription after PUBLISH_OK.
- **Cost**: two shapes for one problem, that the peer can answer or end a request before the call returns. Each race of PUBLISH needed its own rule.
- **Cleaner**: both make one kind of pending record before the write. An answer confirms it, an early end marks it, and a failed or cancelled call drops it.
- **Size and risk**: M. The Quint models of these requests must follow.

## Send a Joining FETCH for a published track

- **Now**: `fetch_relative_joining` (`domains/subscriber/fetch.rs`) sends a standalone FETCH when the subscription came from a PUBLISH. The publishing side already serves a draft-18 Joining FETCH of such a subscription.
- **Cost**: the client computes the range itself, so objects published between its view and the publisher's can be missed or sent twice (*unverified* as a visible bug). It is also a second path to keep right.
- **Cleaner**: on draft-18, send the Joining FETCH with the PUBLISH's Request ID, as §5.1 allows.
- **Size and risk**: S to M. A peer that does not serve it refuses the FETCH, so older releases need the standalone path or a documented minimum version.

## One absolute start position for a publication

- **Now**: `FilterType::start_location` is evaluated on both sides with each side's own Largest Object: by the publisher (`OriginalPublisher`), by a subscriber that updates a subscription, twice in `domains/session/migration_task.rs`, and by the relay in `DeliveryControl`. The accepting side sends a relative filter, such as `NextGroupStart`, in PUBLISH_OK.
- **Cost**: the two sides can compute different starts when an object is published while PUBLISH_OK is on its way.
- **Cleaner**: the side that accepts a PUBLISH knows the Largest Object it was told, so PUBLISH_OK states one absolute start.
- **Size and risk**: S to M. An absolute start makes the publisher send what it published meanwhile. Whether every caller wants that is *unverified*.

## One writer per draft-18 request stream

- **Now**: two tasks write the last messages of an incoming request stream: `send_on_incoming` (`version/draft18.rs`) on the application's task, and `publish_done_received` and `end_stream` (`incoming.rs`) on the reader's. Values such as `publish_done_received` and `answer_written` decide who finishes the stream.
- **Cost**: each new message needs an argument about both orders. A REQUEST_UPDATE answer that an early PUBLISH_DONE dropped was one such bug.
- **Cleaner**: the reader task does every write, and the application sends it commands through a channel.
- **Size and risk**: L. The reader must not stop reading while a write is blocked, and an application call must still learn whether its write failed.
