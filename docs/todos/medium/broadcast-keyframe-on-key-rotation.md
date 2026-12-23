# [S] Request a keyframe after a key rotation

Next: notify each source's `keyframe_requests` when `NamespaceKeys::send_key_changes` fires, as a late audio configuration does at `crates/broadcast/src/track_publisher.rs:201`.

## Goal

A joiner with only the new key still waits up to 30 s for video: the open group's keyframe is sealed with the old key, and `KeyFrameWait` drops deltas without asking (`sdk/js/src/media/internal/decoders/keyFrameWait.ts:16`). A still screen repeating its picture never reaches the 60-object new-group threshold (`sdk/js/src/media/player/trackSubscriptions.ts:22`), so it waits until the keyframe interval.

## Plan

Request one keyframe per rendition per rotation from the send-key change signal; ask about the extra bitrate at every rotation before doing it.
