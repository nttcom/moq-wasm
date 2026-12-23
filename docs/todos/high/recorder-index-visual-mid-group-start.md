# [S] Index a recorded video track that starts inside a group

Next: in `video_events` (`services/recorder/src/visual_index.rs:348`), skip the samples before the first keyframe, then find out why the archive starts there (`services/recorder/src/archive.rs:179`).

## Goal

`recorder index-visual` indexes a MoQ recording whose archived video starts at an object other than 0. Today it fails with `video sample before a VideoConfig` (`crates/transcode/src/frames.rs:125`).
All 16 test recordings of a `moq-broadcast` participant failed. The four archives opened start at object 1 or 15.

## Plan

Open question: the recorder subscribes with `NextGroupStart`, so an archive should start at object 0.
