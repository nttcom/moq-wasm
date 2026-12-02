# [M] Check a media source's tracks against earlier raw registrations in native code

Next: add a check-only `OriginalPublisher` call (retention and delivery, changing nothing) and a `broadcast` helper that walks a source's track names, callable from Python's sync `add_media_source`.

## Goal

Python drops `_Registration` / `_refuse_other_registrations` (`sdk/python/python/moq_wasm/_session.py`); a raw `publish_track` before a media source still fails at `add_media_source` with `ValueError`.
Native registers media tracks late, in `TrackPublisher` tasks, so the JS and Rust SDKs report the same conflict only when a push fails with `Stopped`.

## Plan

Rejected 2026-12-02: reserving tracks in `MediaSource::new` (async `new`, breaking Rust; Python still too late) and a sync `OriginalPublisher` rework.
Open: the binding would `block_on` the origin lock from the asyncio thread; the message becomes native's, and a datagram track never written stops conflicting.
