# Browser SDK ideas

Paths are relative to `sdk/js/src/` unless they start with a top-level directory.

## One loop that owns the catalog subscription

- **Now**: `BroadcastCatalog` (`media/player/broadcastCatalog.ts`) keeps its state in `starting`, `generation`, `newestGroupId`, `latest` and `decryptionErrors`, and a module-level `unansweredSubscribes` map holds SUBSCRIBEs across instances. `subscribe`, `sendSubscribe` and `waitForPublisher` each compare `generation` after an `await`, and `publisherLeft` compares it when it is called.
- **Cost**: each new `await` needs its own check, and no single field says whether the catalog is waiting, subscribed or refused. `docs/todos/medium/js-sdk-catalog-refused-wait.md` is a state that only the log shows.
- **Cleaner**: one loop subscribes, reads to the end and waits for the publisher again. `start` and `close` only start and abort it, and the loop holds one state value.
- **Size and risk**: M. The order of the listener callbacks is visible to applications, so it must stay the same.

## One track identity

- **Now**: `media/catalog.ts` has `NamedTrack`, `namedTrack` and `sameTrack`, but only the seek code uses them. `LivePlayer.replaceTracks` and `resubscribe` (`media/player/livePlayer.ts`) compare the name and the namespace by hand, `groupWindow` (`reviewSession.ts`) and `receivedKey` (`trackSubscriptions.ts`) each build a JSON key, and `LivePlayer.selectedTrack`, `handleLocObject` and `VideoSwitcher.acceptOutgoing` compare the name alone.
- **Cost**: two tracks with one name in different namespaces can be taken for each other where only the name is compared. `NamedTrack.namespace` is joined with `/`, so an element that contains `/` is ambiguous too.
- **Cleaner**: resolve `{ namespace, name }` once when the catalog is parsed, keep the namespace as elements, and give the type its one `key` and one comparison.
- **Size and risk**: M. Mechanical, but it touches the live path and the review path.

## No separate path for audio of another namespace

- **Now**: `ReviewSession.awaitAudioRange` (`media/player/reviewSession.ts`) has a `fromOtherBroadcast` branch that calls `sharesVideoIds(..., false)`, beside the same decision in `SeekTimeline.audioSharesVideoIds`.
- **Cost**: two places decide whether audio can be located by the video's Group IDs, with different defaults. `docs/todos/medium/js-sdk-rewind-before-join-audio-of-another-broadcast.md` is a bug in this area.
- **Cleaner**: the audio groups know whether they belong to the video's namespace, and one method gives the answer and its default.
- **Size and risk**: S, after the track identity idea above.

## One helper that follows a track

- **Now**: four loops subscribe again after a track ends: `CallStates.run` (`media/callStates.ts`, 500 ms, with a rendezvous), `subscribeTranscript` (`media/transcript.ts`, 1 s), `BroadcastCatalog.waitForPublisher` (2 s, with a rendezvous), and `LivePlayer.waitForPublisher` for given tracks. The robot-teleop example has one of its own.
- **Cost**: each picks its own delay, its own rule for when to retry, and its own abort check.
- **Cleaner**: one `followTrack` helper yields objects across subscriptions and takes the delay and the codes that end it. The end of a subscription reaches the caller as an event.
- **Size and risk**: M. The helper needs an optional rendezvous, which the call states, the catalog and robot-teleop use. Start with the transcript, which has none.

## Hold the pending rendition in VideoSwitcher

- **Now**: `LivePlayer.spliceVideo` writes the new rendition to `selected.video` before the switch is done, and `abandonVideoSwitch` writes the previous name back. `resubscribe` and `setDeliveryTimeout` call `videoSwitcher.abandon()` without writing it back. `TrackSubscriptions.open` returns a subscription it does not keep until `handOver`, so `unsubscribeAll` does not know it.
- **Cost**: the selection can name a rendition that never plays, and each path that abandons a switch must remember two cleanups. `docs/todos/medium/js-sdk-switch-to-removed-rendition.md` is about the same switch.
- **Cleaner**: `VideoSwitcher` owns the pending rendition and the selection is derived from it. `TrackSubscriptions` keeps at most one pending subscription per kind, so it can end them all.
- **Size and risk**: M. ABR and the manual choice both go through this path.

## One CMAF sink per review

- **Now**: `CmafReview` (`media/player/cmafReview.ts`) keeps one `sink` and a `needsOpen` flag across reviews, and `PictureStage.replace` (`media/player/pictureStage.ts`) closes only the sink it knew as the previous one. Only `ReviewPlayout` implements `ClockFollower`, so `LivePlayer.playCmafReviewWindow` releases the clock through `locReview.playout` on behalf of CMAF.
- **Cost**: a method must check `needsOpen` to know whether the sink is its own (`playOut` does). `docs/todos/medium/js-sdk-cmaf-review-unshown-successor.md` and `js-sdk-picture-stage-closes-twice.md` come from unclear ownership of the sink.
- **Cleaner**: each `ReviewSession` owns its sink, the stage closes every sink that is not on screen, and `CmafReview` implements `ClockFollower` itself.
- **Size and risk**: M to L. Replacing a picture without a black frame needs two sinks alive for a moment.

## Queue the SUBSCRIBEs of one track in MoqSession

- **Now**: a second SUBSCRIBE of a track is refused while the first is unanswered. `unansweredSubscribes` in `broadcastCatalog.ts` waits for the first, for the catalog track only, while `media/transcript.ts` retries after `DuplicateSubscription`.
- **Cost**: every caller that can restart quickly needs its own answer to the same refusal.
- **Cleaner**: `MoqSession.subscribe` waits for an unanswered SUBSCRIBE of the same track before it sends another.
- **Size and risk**: S to M. It changes when a public method sends, and an application that relies on the refusal would wait instead.

## Move the CMAF review tests to their own file

- **Now**: about ten CMAF review tests are in `media/player/livePlayer.test.ts` (about 2,600 lines), and `cmafReview.test.ts` has four.
- **Cost**: a reader of `cmafReview.ts` misses most of its tests.
- **Cleaner**: move them, and share the player fixtures from a test helper file.
- **Size and risk**: S. No product code changes.

## Let catalogText wait for the publisher

- **Now**: `catalogText` (`media/player/broadcastCatalog.ts`) rejects as soon as the publisher is absent, although `BroadcastCatalog` keeps waiting for it. `awaitCatalogText` in `services/console/web/src/recordingPlayback.ts` repeats the listener code with a timeout to get the other behaviour.
- **Cost**: an application that starts before the publisher copies the code.
- **Cleaner**: `catalogText` takes an `AbortSignal` or a timeout, and waits through an absent publisher when one is given.
- **Size and risk**: S. The default must stay as it is, since applications may rely on the rejection.

## Make RequestError once, at the wasm boundary

- **Now**: `refused_error` (`sdk/js/wasm/request_error_code.rs`) makes a plain `Error` with a bigint `code`, and `request` (`core/requestError.ts`) turns it into a `RequestError` at about ten call sites.
- **Cost**: a new method that forgets `request` throws an error that applications cannot branch on.
- **Cleaner**: wasm throws the `RequestError` class itself, imported from a JavaScript snippet or registered at start.
- **Size and risk**: S to M. Whether the package's bundler setup keeps one copy of that class is *unverified*.

## Check numbers once, in wasm

- **Now**: `sdk/js/wasm/session.rs` takes `u8` and `u32`, and wasm-bindgen wraps a value out of range silently. So `core/session.ts` (`checkInteger`, `checkRequiredInteger`, `checkDeliveryTimeout`, `checkSubscribeNumbers`), `media/localBroadcast.ts` and `trackSubscriptions.ts` check first.
- **Cost**: a method without the check sends a wrong number and reports nothing.
- **Cleaner**: wasm takes `f64`, as `retention_ms` already does, and one Rust function converts or throws.
- **Size and risk**: S. The error messages move to Rust, and tests compare some of them.

## One state per name in LocalBroadcast

- **Now**: `LocalBroadcast` (`media/localBroadcast.ts`) spreads the names in use over `sources`, `pending`, `closing`, `rawTracks` and `offers` (event timelines). `addSource` and `publishTrack` pass different unions of them to `checkName`.
- **Cost**: whether a name is free depends on who asks. `docs/todos/medium/js-sdk-add-source-name-being-removed.md` and `docs/todos/low/js-sdk-remove-source-during-add.md` are gaps between the collections.
- **Cleaner**: one map from name to a state: adding, live, closing, raw track, or event timeline.
- **Size and risk**: M. The class has a tla-ts model in `docs/architecture/wasm/models/`, which must follow.
