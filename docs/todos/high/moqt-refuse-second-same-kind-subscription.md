# [L] Refuse a second subscription to a track in one role on a connection

Next: make a member's camera and screen recordings share one `catalog` subscription (`services/recorder/src/room_recording.rs:485`); both SUBSCRIBE it on one session today.

## Goal

Draft-18 §5.1 allows one subscription per track and role on a connection and MUST refuse a second with DUPLICATE_SUBSCRIPTION. `TrackSubscriptions` (`crates/moqt/src/modules/moqt/version/track_subscriptions.rs`) refuses only a SUBSCRIBE and a PUBLISH that meet, so a second SUBSCRIBE or a second PUBLISH of a track still goes through.
Enforcing all of it on 2026-12-02 failed `cargo test -p recorder` (`a_catalog_that_swaps_the_recorded_rendition_starts_the_next_archive`) and 2 Python SDK tests.

## Plan

First give these callers one subscription per track: recorder room recording and archive switch (`archive.rs:117`, `ArchiveTrack` never UNSUBSCRIBEs), Python SDK followers of one track (`sdk/python/python/moq_wasm/_session.py:583`, `tests/test_subscription.py:480`, `tests/test_media_source.py:199`), and `CatalogReader::open`, which drops its `Subscription` (`crates/broadcast/src/catalog_reader.rs:17`).
Then refuse a request into a role whose holders are non-empty, in `TrackSubscriptions::sent` and `received`; draft-14 keeps INTERNAL_ERROR.
Open: on draft-18 a re-SUBSCRIBE right after an UNSUBSCRIBE (a stream reset) may reach the peer first and be refused.
