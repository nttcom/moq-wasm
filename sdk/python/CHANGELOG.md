# Changelog

## 0.2.2

- The pipecat transport passes on the silence that a browser microphone with
  `skipSilence` leaves out, so a voice activity detector still ends the turn.
  Code that reads audio objects directly must handle the gaps by
  `timestamp_micros`.

- `TrackWriter.write(..., extension_headers=...)` raises when an even ID carries
  `bytes`, an odd ID carries an `int`, or an odd ID carries more than 65,535
  bytes, instead of sending an object other readers cannot decode.

- `KeyRing.on_key_rotation_needed` raises `RuntimeError` when called outside a
  running event loop, and its watch task no longer keeps the `KeyRing` alive
  after the ring is dropped.

- Fixed `TrackWriter.next_subscriber()` not resolving for subscriptions the
  broadcast accepts itself (the catalog, declared tracks, and offered
  timelines).

- End-to-end encrypted broadcasts:
  - The catalog is resent immediately when the send key changes, so a joiner
    holding only the new key sees it without waiting for the refresh interval.
  - A broadcast can publish its own `catalog` track with the default retention;
    the track keeps the retention it was registered with.
  - Objects cached before a track is published again with another priority can
    be decrypted when a subscriber fetches them.
  - An object that fails decryption logs one WARN per track, key ID, and failure
    kind instead of being dropped silently, and the catalog JSON is no longer
    logged at DEBUG level.
  - Keyed group readers no longer pass an empty Normal object through as
    decrypted; a relay can no longer inject forged extension headers this way.
  - Writing to a track after `end()` no longer makes the track subscribable
    again, and timeline or chat writes no longer grow a record without limit
    while a subscriber stays connected.
  - Encrypting and decrypting objects is faster on ARM64.

- Connections accept 1,000 concurrent unidirectional streams instead of 100
  (#2849).

## 0.2.1

- End-to-end encryption (MoQT Secure Objects, AES-128-GCM) on draft-18
  sessions: create a `moq_wasm.media.KeyRing` with
  `KeyRing.with_send_key(key_id, key)` or `KeyRing.receive_only()` and pass
  `keys=` to `create_broadcast`, `LocalBroadcast`, `RemoteBroadcast`,
  `watch_broadcasts`, `Session.subscribe`, `subscribe_current_group`,
  `subscribe_group_start`, or `fetch` (other sessions raise `ValueError`).
  Rotate by calling `add_key` on every endpoint before `set_send_key` on the
  sender, retire old keys with `remove_key`, and register
  `on_key_rotation_needed` for the 75% AEAD-limit signal
  (`KeyRotationNeeded`).

- `LocalBroadcast.add_media_source` takes
  `audio_delivery="stream" | "datagram"` (default `"stream"`). `"datagram"`
  sends each audio object in a datagram of its own, so a lost packet is skipped
  instead of holding up the audio behind it. The catalog marks the track, and
  `RemoteBroadcast.follow` and the SDKs' players read it object by object.

- `MediaSource.end_audio_group()` ends the open audio-only group with an End of
  Group status object; the next audio starts a new group. The pipecat
  transport closes the audio group at speech end and interruption, so a viewer
  can replay the last utterance and return to live.

- The pipecat output's audio objects carry their LOC Audio Level, so players
  can show the bot's audio level and voice activity. `moq_wasm.codecs` adds
  `AudioLevel` and `OpusEncoder.encode_with_level` / `finish_with_level`;
  `encode` and `finish` still return bare packets.

- `TrackWriter.write` accepts `extension_headers=` (a list of
  `(id, int | bytes)`) for flat LOC properties.

- The GitHub Release includes Windows x64 wheels.

- Fixed: `MediaSource.keyframe_request()` also resolves when a subscriber
  starts taking the video or a rendition of an `on_demand` source, so a viewer
  that joins while a group is open gets a keyframe at once from an encoder that
  answers the request.

## 0.2.0

- Breaking: a draft-18 session holds one subscription per track (draft-18
  §5.1). The relay enforces it, so it starts when the relay is updated, also
  for earlier SDK versions. While one is open, a second `subscribe`,
  `subscribe_current_group` or `subscribe_group_start` of the track waits up
  to 1 s for it to end and then raises `RequestError` instead of being
  accepted. Its `reason` is `"duplicate subscription"` and its `code`
  `RequestErrorCode.INTERNAL_ERROR`. A second `RemoteBroadcast.catalogs()` of
  a namespace raises the same. A second `follow()`, `subscriptions()`,
  `event_timeline()` or `follow_pictures` of the track yields nothing and
  retries each second until the first ends. draft-14 sessions still accept a
  second subscription. To migrate, read each track once per session and
  share its objects, close the first subscription before subscribing again,
  or give the second reader a session of its own:

  ```python
  # before
  first = await session.subscribe(namespace, "chat")
  second = await session.subscribe(namespace, "chat")
  # after
  first = await session.subscribe(namespace, "chat")
  other = await moq_wasm.connect(url)
  second = await other.subscribe(namespace, "chat")
  ```

- Breaking: `PublishDone.code` is the PUBLISH_DONE code's name, a `str` such
  as `"TRACK_ENDED"`, the same on every draft, instead of a draft-14 number.
  On a draft-18 session the number swapped EXPIRED and TOO_FAR_BEHIND and
  gave 0 for UPDATE_FAILED and EXCESSIVE_LOAD. Compare against the names:

  ```python
  # before
  if done.code == 2: ...
  # after
  if done.code == "TRACK_ENDED": ...
  ```

- Breaking: draft-14 End of Group datagrams follow draft-14 §10.3.1: the
  Object ID (or the Publisher Priority when it is omitted) follows the Group
  ID directly, without the extra `0x01` byte. Where a draft-14 session
  carries End of Group datagrams, upgrade the relay and the peers' SDKs
  together with this one; draft-18 sessions are unaffected.

- Breaking: logs, the `moq_fields` of a log record included, write track
  namespaces and track names in the draft-18 §1.5 text form: fields joined by
  `-`, bytes outside `[A-Za-z0-9_]` as `.xx` (`room/alice` is now
  `room-alice`). Update code and saved log searches that read
  `track_namespace` and `track_name`.

- Breaking: an `atexit` hook registered before `moq_wasm` was imported can no
  longer use the SDK's async calls: a new call raises `RuntimeError`, and one
  in flight never finishes. Register the hook after importing `moq_wasm`.
  This fixes Rust panics and segmentation faults in a process that exits
  while SDK calls are in flight.

- `Session.subscribe`, `subscribe_current_group` and `subscribe_group_start`
  take `rendezvous_timeout` (seconds): on draft-18 the relay holds the
  SUBSCRIBE until the track's publisher appears, for at most that long (the
  relay caps it), and then rejects it with `RequestErrorCode.TIMEOUT`.
  Without it, and on draft-14, a track without a publisher is rejected at
  once with `TRACK_DOES_NOT_EXIST`.

- `Subscription.with_end_of_group()` iterates the objects together with each
  End of Group status object (`status` 3, empty payload), and
  `RemoteBroadcast.follow()` and `subscriptions()` yield them with
  `end_of_group=True`. `follow_pictures` gives the last pictures of a group
  with B-frames at its End of Group instead of when a later group evicts its
  decoder.

- `OpusEncoder(noise_suppression=True)` removes steady background noise with
  RNNoise before encoding and keeps voices. Its output runs 10 ms behind the
  input: `finish()` pushes the last 10 ms out, and `held_micros` counts them
  until then.

- `LocalBroadcast.add_media_source(..., audio=None)` publishes a video-only
  source: it claims no audio track, lists no `audio` placeholder in the
  catalog, and its `configure_audio` raises `ValueError`; `MediaSource.audio`
  is then `None`. A source whose audio track is not named `audio` no longer
  claims or lists the `audio` placeholder either.

- A namespace field that contains `/` stays one field: it used to reach the
  relay as several, and one the relay sent was split the same way. A session
  no longer closes when the relay sends a namespace field or track name that
  is not UTF-8; `NamespaceWatch` skips such a namespace and logs it at DEBUG.

- `watch_namespaces([])` watches every namespace on a draft-18 session
  instead of failing; draft-14 sessions still reject it. A `NamespaceWatch`
  read slower than the namespaces change yields one event per changed
  namespace, with its latest state, instead of queueing every event without
  limit.

- A `Subscription` or `NamespaceWatch` collected without `close()` sends
  UNSUBSCRIBE or UNSUBSCRIBE_NAMESPACE instead of staying active at the relay
  until the session ends.

- A session that follows a relay's GOAWAY keeps retrying the new relay, with
  the reconnect backoff, for as long as the old connection lasts, and
  reconnects instead of ending when the relay closes the old connection after
  its GOAWAY, so it is connected again once a relay restarted in place is
  back.

- Leaving a `LocalBroadcast` with media sources sends the media they still
  queue and ends its media tracks and catalog with PUBLISH_DONE before it
  withdraws the namespace (draft-ietf-moq-msf-02 §11.4), instead of
  withdrawing the namespace first.

- A `RequestError` raised because the session closed names the relay's close
  reason and code in its message, e.g. `the session closed before the
  response arrived: authorization token expired (code 24)`.

- When the relay's stream credit runs out, the groups waiting for a stream
  go out in priority order (the subscription's `priority`, then the track's)
  instead of in whichever order they were polled.

- Fixed:
  - a track the relay unsubscribed from not being published again after the
    session reconnected or followed a GOAWAY, until the process restarted;
  - the viewers of a `LocalBroadcast` receiving none of its `video`, `audio`
    or media timeline once their relay had unsubscribed from the track, until
    the publisher reconnected;
  - a `LocalBroadcast` stopping its periodic catalog resend for the rest of
    the session after the relay refused one resend;
  - renditions and audio tracks stalling after a source timestamp went back;
  - every object of a track going to the relay twice when the track's PUBLISH
    crossed the relay's SUBSCRIBE of it;
  - on draft-18, the session ending with `ConnectionLost` when a publish was
    cancelled, a track removed or a broadcast closed before the relay
    answered its PUBLISH;
  - on draft-18, `watch_namespaces` of a prefix right after
    `NamespaceWatch.close()` of the same prefix sometimes being refused;
  - `MediaSource.push_video` returning normally for a non-keyframe after
    publishing failed while the source waited for a keyframe, instead of
    raising `RuntimeError`;
  - `aclose()` of `decode_pictures()` or `follow_pictures()`, and so a
    pipecat input's `cleanup()`, returning while a worker thread still
    decoded, which left a decoded picture behind;
  - a pipecat output that is not live showing its previous still again after
    an assistant image or a synchronized picture replaced it.

- GOAWAY migration, protocol details and limits: a session following a GOAWAY
  no longer drops or cuts short a group delivered on the previous connection
  after a quiet gap, nor mixes up subscriptions after its 256th connection or
  with request IDs or track aliases at or above 2^56 (#2482, #2413); a
  publisher no longer reports an existing group as missing (Prior Group ID
  Gap) after a group's stream failed to open (#2252); `moqt://` connections
  send the URI's authority and path in the draft-14 CLIENT_SETUP too (#2183);
  a `wss://` session allows 1,000 concurrent bidirectional streams, as QUIC
  and WebTransport sessions do (#2402); and a stream read error the transport
  does not map ends the stream instead of panicking (#2428).

## 0.1.0

- Breaking: the `codecs` extra (and so `pipecat`) requires `av>=15`, and the
  `pipecat` extra requires `pipecat-ai>=1.13,<2`.

- Breaking: a request made after the session ended raises what ended it
  (`SessionClosed`, `ConnectionLost` or `TokenExpired`, all subclasses of the
  new `moq_wasm.SessionEnded`) instead of `RuntimeError`; catch
  `SessionEnded` where you caught `RuntimeError` for a closed session.
  `Session.run` and `close()` return only once the session's cleanup
  finished, and entering one `connect()` result twice at once raises
  `RuntimeError`.

- Breaking: without `refresh_token`, the session ends with `ConnectionLost`
  when the relay closes it at the token's expiry, instead of reconnecting with
  the expired token. With it, the token is refreshed five minutes before
  expiry (or halfway through a shorter lifetime) and failed refreshes are
  retried.

- Breaking: `moq_wasm.Subscription`, `Group` and `Fetch` are SDK types
  wrapping the native ones. A read while another waits raises `RuntimeError`,
  and so does reading groups after objects (or the reverse). A read cancelled
  by a timeout no longer loses the object it took, and a request cancelled
  before it returns undoes what the relay accepted. `Subscription.close()`
  sends UNSUBSCRIBE at once.

- Breaking: `NamespaceWatch.close()` is a coroutine that sends
  UNSUBSCRIBE_NAMESPACE, so the prefix can be watched again; await it.

- Breaking: a track has one `TrackWriter` and a namespace one announcement per
  session: `publish_track` or `announce` raises `RuntimeError` until the
  earlier one's `close()` finished, and `publish_track` with another
  `retention_seconds` than the first registration raises `ValueError`.
  `TrackWriter` takes the session as its first argument. The new
  `TrackWriter.close()` ends the track's subscriptions with PUBLISH_DONE, and
  `registered()` waits for the registration.

- Breaking: `LocalBroadcast` holds its namespace and tracks until it is left:
  - Entering it raises `RuntimeError` while another announcement or broadcast
    of the session publishes the namespace, and after it was left
    `publish_track`, `event_timeline`, `add_media_source` and its writers
    raise. Create a new broadcast instead.
  - A media broadcast claims its catalog, LOC, `<video>_timeline`, CMAF,
    `chat` and `audio`-placeholder tracks; give raw tracks other names.
  - Leaving a block that exited normally raises the namespace refusal unless
    it was raised before; leaving ends the subscribers' media and catalog
    subscriptions, even when cancelled.
  - `LocalBroadcast.publish_track` takes `priority`.

- Breaking: media sources check their input:
  - Invalid options raise `ValueError` or `TypeError` from
    `add_media_source`, `add_rendition` and `configure_audio`, and
    `MediaSource.video`, `MediaSource.audio` and `Rendition.name` are
    read-only.
  - Frames pushed before the relay accepted the namespace are dropped:
    `await broadcast.published()` before pushing. `push_video`, `push_audio`
    and `Rendition.push_video` return whether the frame was taken.
  - Once native publishing failed, pushes and configuration raise
    `RuntimeError` instead of logging; rebuild the broadcast.
  - A second concurrent `keyframe_request()` or `demand_change()` raises
    `RuntimeError`.

- Breaking: `RemoteBroadcast.catalogs()`, `follow()` and `event_timeline()`
  return a `moq_wasm.media.Following` instead of an async generator: a
  cancelled read no longer ends the iteration. Read them in
  `contextlib.aclosing(...)`; `async for` keeps working.
  `RemoteBroadcast.subscriptions(name, ...)` and `on_subscribed=` are new.

- Breaking: `watch_broadcasts` raises what ended the session (`SessionEnded`)
  instead of returning, and cancels and waits for its handlers before it
  ends. A republished broadcast's handler starts only after the previous one
  finished.

- Breaking: `Catalog.parse` raises `ValueError` for a catalog without a
  `tracks` array (draft-ietf-moq-msf-02 §5.1.4). `Catalog.init_data(track)`
  returns a track's inline initialization data, and `Catalog.fields` holds
  every root field.

- Breaking: `VideoDecoder.decode(payload, location=None)` returns a list of
  `(picture, location)` pairs, every picture the object completes in
  presentation order, and `flush()` returns the pictures held back.
  `decode_pictures` returns a `Following` and yields every picture of each
  group (B-frames included):

  ```python
  # before
  picture = decoder.decode(payload)
  # after
  for picture, _ in decoder.decode(payload): ...
  ```

- Breaking: `OpusEncoder.encode` raises `ValueError` for a sample rate that
  is not a positive `int` (such as `16000.0`); it now takes a rate that
  changes between calls, and empty PCM. `VideoEncoder.encode` takes `BGR` and
  `BGRA` and raises `ValueError` for another format or a mismatched size.

- Breaking: the chat track's `eventType` is now
  `io.skyway.research.moqt.chat.v1` (was `com.skyway.chat.v1`). Accept both
  names to read the chat of publishers on 0.0.1.

- Breaking: pipecat (`MoqWasmTransport`):
  - It raises `ValueError` for `audio_out_destinations` /
    `video_out_destinations`, `audio_in_filter`, `audio_out_channels` or
    `audio_in_channels` other than 1 or 2, `SoundfileMixer` with stereo
    output, and a nonpositive `audio_out_10ms_chunks`. Run one transport per
    broadcast and one `MoqWasmParticipantInput` per filtered participant.
  - The output encodes Opus at `audio_out_bitrate` (pipecat's default
    96 kbit/s, formerly a fixed 32 kbit/s; pass `audio_out_bitrate=32_000` to
    keep it) and video at `video_out_bitrate`, and publishes stereo with
    `audio_out_channels=2`.
  - A room that cannot open fires `on_error` and leaves the input and output
    unusable; build the `PipelineWorker` with
    `processor_unusable_policy=ProcessorUnusablePolicy.CANCEL` (or `END`).
  - Each processor serves one pipeline run: build each pipeline from
    `input()` / `output()` and a new `MoqWasmParticipantInput`.
  - `ParticipantSink.push_picture` and `MoqWasmTransport.push_picture` return
    whether the picture was passed on.

- pipecat behavior:
  - Speech is written packet by packet at most 100 ms ahead, so an
    interruption stops at the next packet, and the end of an utterance is no
    longer lost at `TTSStoppedFrame`, `EndFrame`, `StopFrame` or a pause.
  - Pictures are written synchronized with the audio, and track messages as
    they reach the output, in frame order.
  - A failed media or message write is a non-fatal `ErrorFrame`; a failed
    participant track is received again with backoff up to 30 s.
  - An image request no picture answers within 5 s gets `{"error": ...}`.
  - `MoqWasmTransport.get_client_id` returns the participant id.

- `moq_wasm.codecs.follow_pictures(remote, name, codec)` follows a video track
  across its subscriptions, decoding each from the start of the current group
  and carrying the Video Config over. `VideoDecoder` and `decode_pictures`
  take `config=` (the LOC Video Config, e.g. an avcC record), decode AV1, and
  `OpusEncoder` / `OpusDecoder` take a channel count.

- `RemoteBroadcast.event_timeline(name, ...)` yields the records of an MSF
  event timeline track, starting with the group the relay holds, without a
  record twice across resubscriptions. `Session.subscribe_current_group`
  takes `priority`, `delivery_timeout` and `group_order`.

- `Session.close()` waits up to 2 s until the relay has acknowledged the
  groups the session finished writing, so a group written just before
  closing is no longer lost.

- `moq_wasm.connect` waits up to 30 s (was 10 s) for a `wss://` relay or the
  WebSocket fallback, fails when no SERVER_SETUP arrives within 30 s, and
  logs a `session connect failed` warning with the reason.

- A media source with `on_demand=True` and `cmaf=True` reports the demand of
  its AAC CMAF track, and `MediaSource.demand_change()` keeps only each
  track's latest unread change.

- `retention_seconds` is honoured on a track no longer written to, and a
  track writer that never calls `next_subscriber` no longer holds memory per
  SUBSCRIBE. Renditions drop frames up to the next keyframe beyond about 300
  queued frames instead of growing memory.

- `session.publish_track` with `datagram=True` accepts a track registered
  again; without it, a track that sent datagrams raises `ValueError`. A
  refused PUBLISH raises `RequestError`. A SUBSCRIBE to a track
  `remove_track` removed is refused with `TRACK_DOES_NOT_EXIST`.

- Telemetry and log delivery no longer stop after one failure, and a NaN or
  unserializable field is sent as its `str`.

- The wheel carries the MIT license, the README and the project's URLs.

- Fixed:
  - exiting a `create_broadcast` block right after publishing sometimes
    hanging;
  - a subscriber missing objects of overlapping or cancelled
    `TrackWriter.write` calls;
  - `Subscription.done()` not resolving when PUBLISH_DONE arrives right after
    SUBSCRIBE_OK;
  - on CPython 3.14.0 to 3.14.6, finished tasks being kept until the session
    ends;
  - a dropped unfinished group ending with a FIN, so subscribers took it for
    complete;
  - an H.264/H.265 frame without a slice being published;
  - media publishing stopping, or CMAF taking another group id than LOC,
    when a frame repeated the previous timestamp, and CMAF samples
    overlapping by one tick.

- GOAWAY migration, protocol limits and malformed input: after a GOAWAY a
  subscription no longer drops or duplicates a group, and a session closed
  during the migration stays closed (#2073, #2074); a request with more than
  32 namespace fields, an empty field on draft-18, or a Full Track Name over
  4,096 bytes raises `RequestError` instead of closing the session (#1740,
  #1812); draft-18 request edge cases, NEW_GROUP_REQUEST throttling and Prior
  Group ID Gap are handled (#2071, #2072, #2085); and draft-14 parsing edge
  cases are handled (#1707, #1738).

## 0.0.1

- The first release of `moq-wasm` for Python, as abi3 wheels for Python 3.11
  and later on Linux x86_64, Linux aarch64 and macOS arm64. The session offers
  draft-18, then draft-14.

- `moq_wasm.connect` opens a session with the method names of the browser
  SDK's `MoqSession`. It follows GOAWAY, replaces a lost connection for up to
  60 s and refreshes the token through `refresh_token`.

- `session.subscribe` takes the browser SDK's options (filter, forward,
  priority, delivery timeout, group order); `subscribe_group_start`, `fetch`
  and `track_status` are added. A subscription reads its objects by group
  (`groups()`), and `done()`, `set_forward`, `set_priority`,
  `request_new_group` and `end_before_group` match the browser SDK.

- `session.publish_track` takes `retention_seconds`, `publish` (send PUBLISH)
  and `datagram`. `write` returns the group id the object went into,
  `write_group` sends a group of its own and `next_subscriber` resolves once a
  SUBSCRIBE is answered.

- A failed request raises `moq_wasm.RequestError` with the draft's
  `message_type`, `code` and `reason`; `ConnectionLost` carries how the
  session closed as `close_info`.

- `moq_wasm.media`: `watch_broadcasts` and `RemoteBroadcast` follow MSF
  broadcasts, and `create_broadcast` publishes a media source with its
  catalog: H.264 video with renditions (`add_rendition`), Opus or AAC audio
  with audio levels, CMAF next to LOC (`cmaf=True`), tracks sent only while
  subscribed (`demand_change`), and `remove_track`.

- `moq_wasm.pipecat.MoqWasmTransport` replaces pipecat's `MOQTransport`
  (`pipecat` extra); `moq_wasm.codecs` wraps PyAV's Opus, H.264 and VP8
  (`codecs` extra).

- `moq_wasm.init` forwards the native module's logs to `logging` and its
  spans to `on_span`, and `telemetry=TelemetryOptions(...)` sends both to an
  observability server, as the browser SDK's `init` does.
