# Changelog

## 0.3.1

- `Telemetry::report_player_stats` and `Telemetry::report_publisher_stats` send
  your player's and audio publisher's statistics to the observability server,
  as the JavaScript SDK does for its own. Each registers a closure that is read
  at every report; dropping the returned `StatsReport` stops it.

## 0.3.0

- Breaking: `BroadcastBuilder::publish_track` and
  `LocalBroadcast::publish_track` return
  `moq_wasm::media::BroadcastTrackWriter` instead of `TrackWriter` (same
  methods). Replace the type name.

- Breaking: `RemoteBroadcast::follow` and `RemoteBroadcast::event_timeline`
  return `Result<_, moq_wasm::e2ee::E2eeError>`, and
  `RemoteBroadcast::catalogs` fails with `E2eeError` instead of `RequestError`.
  Add `?`, or match `E2eeError::Subscribe` where you handled `RequestError`.

- `moq_wasm::e2ee` adds end-to-end encryption
  (draft-ietf-moq-secure-objects-01, `CipherSuite::Aes128GcmSha256_128`) on
  MoQT draft-18 sessions: pass `NamespaceKeys` to
  `BroadcastBuilder::with_keys` (before registering tracks) and
  `RemoteBroadcast::with_keys` to encrypt and decrypt every object. Rotate with
  `add_key` on every endpoint before `set_send_key` on the sender, and watch
  `NamespaceKeys::key_rotation_needed()` for the 75% AEAD-limit signal.

- `MediaSourceOptions::audio_delivery` (default `AudioDelivery::Subgroup`):
  `AudioDelivery::Datagram` sends each audio object in a datagram of its own,
  so a lost packet is skipped instead of holding up the audio behind it. The
  catalog marks the track, and the SDKs' players read it object by object.

- Fixed: `MediaSource::keyframe_request()` also resolves when a subscriber
  starts taking the video or a rendition of an `on_demand` source, so a viewer
  that joins while a group is open gets a keyframe at once from an encoder that
  answers the request.

- `RemoteBroadcast::catalogs()` skips catalogs from a group older than one it
  has already read (msf-02 §5).

- `Catalog::select` with `BitratePreference::Highest` picks the track listed
  first in the catalog on a tie (previously the last).

## 0.2.0

- Breaking: a session holds one subscription per track and role (draft-18
  §5.1). On draft-18, a second `subscribe`, `subscribe_current_group` or
  `subscribe_group_start` of a track the session still subscribes to, like a
  second PUBLISH of a track it still publishes, waits up to 1 s for the first
  to end and then fails with a `RequestError` whose `code()` is
  `RequestErrorCode::DuplicateSubscription`, instead of being accepted. The
  relay refuses it, so this starts when the relay is updated, also for
  earlier SDK versions. draft-14 sessions still accept it. To migrate:
  - read the track through one `Subscription` and pass its objects to every
    consumer in the application;
  - to subscribe again, drop the first `Subscription` or call its `close()`
    first;
  - give a consumer that needs a subscription of its own a second session
    from `moq_wasm::connect`.

  A second `RemoteBroadcast::catalogs()` fails the same way, and a second
  `follow` or `event_timeline` of one track yields nothing while the first
  lives. On both drafts, a `subscribe` of a track the relay already sends
  this session by PUBLISH (through `watch_tracks` or `follow_track`) fails
  with `RequestFailure::DuplicateSubscription`, and one that crosses that
  PUBLISH fails with `RequestFailure::Withdrawn`, instead of delivering every
  object twice.

- Breaking: track namespaces and track names are `moq_wasm::TrackNamespace`
  and `moq_wasm::TrackName`, byte sequences compared exactly (draft-14/18
  §2.4.1), instead of strings: `NamespaceEvent::namespace`,
  `PublishRequest::namespace()` and `track()`, and
  `media::TrackDemand::track_name`. Get text with
  `TrackNamespace::utf8_fields()` and `TrackName::to_str()`; a `TrackName`
  still compares with a `&str`. Their `Display`, which logs use for
  `track_namespace` and `track_name`, is the draft-18 §1.5 form: fields
  joined by `-`, bytes outside `[A-Za-z0-9_]` as `.xx` (`["room", "alice"]`
  is `room-alice`, not `room/alice`), so update saved log searches. Session
  methods take namespace fields and track names as byte slices as well as
  strings, and a field containing `/` stays one field instead of reaching
  the peer as several. A name that is not UTF-8 no longer closes the
  session: `NamespaceWatch` reports it, and `media::watch_broadcasts` skips
  such a namespace.

- Breaking: `Session::moqt_session()` is removed, and with it the low-level
  `moqt::Session` and its `Publisher`
  (`Publisher::begin_publish_subscribed_namespace` has no replacement). Call
  the session (`moqt::client::Session`, which `moq_wasm::Session`
  dereferences to) instead:
  - `announces(namespace)` for
    `moqt_session().publishes_namespace(namespace)`;
  - `connection_generation()` and `moved_past(generation)` for the same
    methods of `moqt_session()`;
  - `refresh_token(token)` for `Subscriber::refresh_authorization_token`;
  - `subscriber()` for the low-level `moqt::Subscriber`, for readers that
    need wire options or raw objects; keep the `Session` alive while it is
    in use.

  `Session::origin()` is now `original_publisher()`, and
  `moqt::publish::Origin` is `OriginalPublisher`.

- Breaking: `PublishTrackOptions` (`on_demand`), `SubscribeOptions` and
  `GroupStartOptions` (`rendezvous_timeout`) have new fields; code building
  them with a struct literal adds `..Default::default()`.

- Breaking: `Session::publish_track` returns
  `Result<TrackWriter, PublishTrackError>` instead of `anyhow::Result`; `?`
  into `anyhow::Result` keeps working. Match
  `PublishTrackError::Request { failure, .. }` for a failed PUBLISH instead
  of downcasting to `RequestFailure`. Registering a track again with another
  `Retention` fails with `PublishTrackError::OtherRetention` instead of
  silently keeping the first one; pass the same `Retention` each time. A
  `catalog` track you write yourself on a `create_broadcast` namespace needs
  `Retention::NewestOnly`, which the broadcast serves its catalog with.

- Breaking: `Fetch::next` and `Group::next` fail with `FetchReadError` and
  `moqt::client::GroupReadError` instead of `anyhow::Error`; their
  `Reset(DataStreamResetCode)` names the code the publisher reset the stream
  with. `?` into `anyhow::Result` keeps working; convert with
  `anyhow::Error::from` where an `anyhow::Error` is required.

- Breaking: `RequestFailure::SessionClosed` carries
  `Option<TransportClose>`; match it as `RequestFailure::SessionClosed(_)`.
  Its message names the peer's close reason and code, e.g. `the session
  closed before the response arrived: authorization token expired (code
  24)`. A REDIRECT from a draft-18 peer (draft-18 §10.6.1) fails the request
  with `RequestFailure::Redirected` instead of
  `RequestFailure::Rejected { code: RequestErrorCode::Redirect, .. }`;
  `redirect()` on it and on `RequestError` returns the `moq_wasm::Redirect`
  (Connect URI and Full Track Name) to retry with, and `code()` still
  returns `RequestErrorCode::Redirect`.

- Breaking: `MediaSourceOptions::audio` is `Option<String>` (default
  `Some("audio".into())`); wrap a custom audio track name in `Some(...)`.
  `None` makes a video-only source, which refuses audio with
  `MediaSourceError::InvalidMedia` and lists no audio track in the catalog.
  A source whose audio track has another name no longer lists a
  never-written `audio` track.

- Breaking: draft-14 End of Group datagrams follow draft-14 §10.3.1 Figure
  31, without the extra `0x01` byte after the Group ID. Upgrade the relay
  and the other SDKs of a draft-14 session together; draft-18 sessions are
  unaffected.

- With `ConnectOptions::refresh_token`, the session refreshes its token 5
  minutes before `exp`, or halfway through a lifetime shorter than 10
  minutes, and gives each refresh 30 s. A refresh fails when `RefreshToken`
  fails, returns a token of another app or one that does not expire later,
  or the relay refuses the token; it is retried every 30 s (sooner near
  `exp`) until `exp`, and `SessionEnd::TokenExpired` comes at `exp`, not
  30 s before. To refresh yourself, `refresh_token(token)` sends a new token
  to the relay and presents it on later connections, and
  `keep_token_fresh(RefreshToken)` returns a `moqt::TokenKeeper` that
  refreshes the token until dropped.

- New on the session (`moqt::client::Session`) and its requests:
  - `rendezvous_timeout` in `SubscribeOptions` and `GroupStartOptions`: the
    relay holds the SUBSCRIBE until the track's publisher appears (draft-18
    RENDEZVOUS_TIMEOUT, capped by the relay) and rejects it with
    `RequestErrorCode::Timeout` if none does.
  - `unannounce(namespace)`, `url_scheme()`, `close_with_error(code, reason)`
    and `transport_stats()`, the current connection's path statistics.
  - `publish(namespace, track)` sends PUBLISH for a track already registered
    with `publish_track`.
  - `RequestFailure::code()` and `reason()` return the error code and reason
    phrase directly, as `RequestError` does.

- New on a raw track:
  - `Subscription::next_event()` returns each object as `next` does, and
    also `SubscriptionEvent::Reset { group_id, code }` for a subgroup stream
    the publisher reset and `SubscriptionEvent::EndOfGroup` for an End of
    Group status object.
  - `PublishDoneCode::name()`, on `PublishDone::code`, returns the
    PUBLISH_DONE code's name, such as `TRACK_ENDED`, the same on every
    draft.
  - `TrackWriter::demand_change()` returns whether a subscription is in
    Forward State 1, the current value first and then the latest after each
    change; it needs `PublishTrackOptions::on_demand: true`.
  - `TrackWriter::end()` ends every subscription to the track with
    PUBLISH_DONE; `publish_track` makes it subscribable again.

- New in `moq_wasm::media`:
  - `Catalog::new(tracks)` builds an MSF catalog and `Catalog::to_bytes()`
    returns its JSON to write with `TrackWriter::write_group`; a
    `CatalogTrack` with a `namespace` lists a track of another broadcast.
    `TrackRole::as_str()` and `Packaging::as_str()` return the catalog
    string, and `CatalogTrack::still_frame_repeat` holds a browser
    publisher's `io.skyway.research.moqt.stillFrameRepeat` (ms).
  - `loc_timestamp_micros(headers)` reads the LOC Timestamp of a received
    object as wall-clock µs since the Unix epoch (`None` when absent or in
    media time), and `loc_timestamp_headers(micros)` builds the extension
    headers to pass to `TrackWriter::write`.
  - `AnnexBSplitter` cuts an H.264/H.265 Annex B byte stream read in chunks
    of any size (e.g. an encoder's stdout) into the access units
    `MediaSource::push_video` takes: `AnnexBSplitter::new(codec)`, then
    `push(chunk)` for each read and `finish()` at the end.
  - `NoiseSuppressor` suppresses steady background noise (RNNoise) in one
    channel of 48 kHz PCM before your encoder: `process(&mut samples)`
    replaces the samples, in `-1.0..=1.0`, with the denoised ones 10 ms
    (`NoiseSuppressor::LATENCY_SAMPLES`) behind. Use one per channel.
  - `MediaSource::subscribed(kind)` and `unsubscribed(kind)` resolve once
    the relay holds a subscription to the video or audio track, in either
    Forward State, or holds none. Unlike `demand_change`, they tell a track
    the relay dropped from one nobody wants; pushes succeed either way.

- `moq_wasm::telemetry::layer(TelemetryOptions { url, page })` returns a
  `tracing_subscriber::Layer` and a `Telemetry`: the layer queues the app's
  logs and closed INFO or higher spans for an observability server's
  `/api/client-telemetry`, as the JavaScript and Python SDKs' `telemetry`
  option does, and `Telemetry` posts them every 10 s; await
  `Telemetry::flush` before exiting. Records of a session's tasks and of
  futures passed to the new `Session::scoped` carry the session's latest
  token; others are sent without one.

- `LocalBroadcast::close()`, and dropping a `LocalBroadcast` without it,
  sends the media its `MediaSource`s still queue, then ends their tracks,
  the other tracks and the catalog with PUBLISH_DONE before
  PUBLISH_NAMESPACE_DONE (draft-ietf-moq-msf-02 §11.4).

- A session that follows a relay's GOAWAY keeps retrying the new relay, with
  the reconnect backoff, for as long as the old connection lasts. When the
  relay closes the old connection after its GOAWAY, the session reconnects
  instead of ending, so it is connected again once a relay restarted in
  place is back.

- Streams that wait for the peer's stream credit open in priority order
  (Subscriber Priority, then Publisher Priority), and a WebSocket (QMux)
  connection allows 1,000 concurrent bidirectional streams, as QUIC and
  WebTransport do.

- An empty namespace prefix watches every namespace on draft-18 sessions
  instead of failing; draft-14 sessions still reject it. A `NamespaceWatch`
  read slower than the peer announces yields one event per changed namespace
  with its latest state, instead of queueing every event without limit.

- Fixed:
  - dropping a `Subscription`, `NamespaceWatch` or `TrackFollower` without
    `close()` leaving it active at the relay until the session ended;
    dropping inside a Tokio runtime now sends UNSUBSCRIBE or
    UNSUBSCRIBE_NAMESPACE, and watching the same prefix again waits until
    the relay has ended the previous watch;
  - `Subscription::next_group` called while `next` waits, or the reverse,
    blocking on an idle track instead of failing at once;
  - a track the relay unsubscribed from staying off the new connection
    after the session reconnects or follows GOAWAY, until the process
    restarted;
  - a relay that had unsubscribed from the PUBLISH of a broadcast's `video`,
    `audio` or media timeline getting `TRACK_DOES_NOT_EXIST` for its
    SUBSCRIBE, so its viewers received none of them until the publisher
    reconnected; a broadcast now answers a SUBSCRIBE for any track its
    catalog lists;
  - a catalog resend the relay refused stopping the periodic catalog resend
    of a `LocalBroadcast` for the rest of the session;
  - renditions and audio tracks stalling after a source timestamp rewinds;
  - `MediaSource::push_video` and `push_audio` reporting the cause of a
    publishing failure in `MediaSourceError::Stopped` on the first call
    only, and a later non-keyframe succeeding while the source waited for a
    keyframe;
  - on draft-18, dropping a publish or ending a track before the relay
    answered its PUBLISH closing the session.

- GOAWAY migration and protocol details: a subscription no longer drops or
  cuts short a group after a quiet gap during migration, and sessions with
  many migrations or request IDs at or above 2^56 keep their subscriptions
  apart (#2413, #2482); Prior Group ID Gap after a failed stream open
  (#2252); a PUBLISH starts at the PUBLISH_OK filter's location (#2152);
  `moqt://` connections send the URI's authority and path in draft-14
  CLIENT_SETUP too (#2183); a subgroup with ID 2^64 - 1 is no longer taken
  for a datagram (#2401); an unmapped stream read error ends the stream
  instead of panicking (#2428).

## 0.1.0

- Breaking: `moqt::Subscription` has a new `end: SubscriptionEnd` field; code
  building it with a struct literal adds `end: SubscriptionEnd::default()`.

- Breaking: `Subscriber::subscribe_update` and
  `moqt::subscribe::SubscribeUpdateOption` are removed; use
  `Subscription::set_priority` or `end_before_group`.

- Breaking: an object of a track with `Retention::For(duration)` expires once
  its age reaches `duration`, also when the track is no longer written to, so
  `Retention::For(Duration::ZERO)` caches nothing; use `Retention::NewestOnly`
  to keep the newest object.

- `moq_wasm::robotics` runs a robot room: `run_robot(session, broadcast,
  config)` runs the `Robot` of the `<room>/robot` broadcast, and
  `offer_actions(broadcast)` returns a `Driver` that sends `action` chunks
  from an operator or policy broadcast. `Robot`, `Driver`, `Command`,
  `HoldReason`, `ArbiterConfig`, `State` and `decode_object` are re-exported.

- New on the session (`moqt::client::Session`):
  - `follow_track(namespace, track)` returns a `TrackFollower` that follows a
    track across the publishers that serve it.
  - `watch_tracks(prefix)` returns a `TrackWatch` of the namespaces and
    PUBLISH requests one SUBSCRIBE_NAMESPACE brings; `TrackWatch::next`
    returns `None` once the session ends.
  - `PublishTrackOptions::priority` sets a track's Publisher Priority
    (default 128).
  - `moqt_session().publishes_namespace(namespace)` tells whether the session
    publishes a namespace, and `Publisher::begin_publish_subscribed_namespace`
    sends a namespace only on the peer's SUBSCRIBE_NAMESPACE.

- `moq_wasm::connect` fails when the relay accepts the connection but sends no
  SERVER_SETUP within 30 s, instead of waiting forever.

- `moq_wasm::media::Catalog::parse` returns `CatalogParseError::Malformed` for
  a catalog without a `tracks` array (draft-ietf-moq-msf-02 §5.1.4), and the
  media timeline lists each group's capture time in Unix milliseconds, the
  LOC Timestamp's clock (§7.1.1).

- A SUBSCRIBE to a track `MediaSource::remove_track` removed gets
  `TRACK_DOES_NOT_EXIST` until the track is published again; FETCH still
  returns its cached objects.

- Memory no longer grows without bound: `Rendition::push_video` drops frames
  up to the next keyframe beyond about 300 queued frames (and
  `MediaSource::keyframe_request` resolves), `MediaSource::demand_change`
  takes `&self` and keeps only each track's latest unread change, and a
  `TrackWriter` that never calls `next_subscriber` no longer holds memory per
  SUBSCRIBE.

- Fixed:
  - `Subscription::done` not resolving when PUBLISH_DONE arrives right after
    SUBSCRIBE_OK;
  - on draft-18, a PUBLISH the peer accepted and at once unsubscribed failing
    with "request stream reset";
  - answering a request handler twice sending both answers;
  - `follow_track` resubscribing to a publisher that withdrew its namespace.

- GOAWAY migration and protocol details: after a GOAWAY a subscription no
  longer drops or duplicates a group, and a session closed during the
  migration stays closed (#2073, #2074); NEW_GROUP_REQUEST throttling and
  Prior Group ID Gap are sent correctly (#2071, #2072).

## 0.0.1

- The first release of `moq-wasm` for Rust, as a git dependency on the
  `rust-sdk-v0.0.1` tag, tested on Linux x86_64, Linux aarch64 and macOS
  arm64. The session offers draft-18, then draft-14.

- `moq_wasm::connect` opens a `Session`, which dereferences to
  `moqt::client::Session` for publishing, subscribing, fetching and watching
  namespaces. It follows GOAWAY and replaces a lost connection for up to
  60 s; `ConnectOptions::refresh_token` keeps its token fresh, and
  `closed()` says how it ended (`SessionEnd`).

- `moq_wasm::media::create_broadcast` publishes a broadcast: tracks and MSF
  event timelines registered before its namespace, and media sources of
  encoded H.264, H.265, VP8, VP9 or AV1 video (with renditions) and AAC or
  Opus audio, with the catalog the browser and Python SDKs read.

- `moq_wasm::media::watch_broadcasts` runs a handler per broadcast under a
  prefix, skipping the session's own; a `RemoteBroadcast` reads its
  catalogs, follows a track and reads an event timeline, and
  `Catalog::select` picks a track.
