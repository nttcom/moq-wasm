# [L] Refuse a second subscription to a track in one role on a connection

Next: list the SDK and example uses that subscribe one track twice on a session, starting with two `LivePlayer`s of one namespace (`sdk/js/js/src/media/player/livePlayer.ts`), and decide what each does once the second is refused.

## Goal

Draft-18 §5.1 allows one subscription per track and role on a connection and MUST refuse a second with DUPLICATE_SUBSCRIPTION. `TrackSubscriptions` (`crates/moqt/src/modules/moqt/version/track_subscriptions.rs`) refuses only a SUBSCRIBE and a PUBLISH that meet, so a second SUBSCRIBE or a second PUBLISH of a track still goes through.

## Plan

`recorder`, `CatalogReader` and the Python SDK tests hold one subscription per track; check `tests/` and the browser E2E suites with the refusal on.
Then refuse a request into a role whose holders are non-empty, in `TrackSubscriptions::sent` and `received`; draft-14 keeps INTERNAL_ERROR.
Open: on draft-18 a re-SUBSCRIBE right after an UNSUBSCRIBE (a stream reset) may reach the peer first and be refused.
