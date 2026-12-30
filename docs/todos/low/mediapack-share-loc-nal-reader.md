# [S] Read LOC NAL payloads in one place

Next: make `NalTrack` (`crates/mediapack/src/loc/demuxer.rs:199`) public and use it in `sdk/mobile/src/player/video_payload.rs:23`.

## Goal

One reader turns a LOC video object into Annex B. `VideoPayload` in `sdk/mobile` repeats the framing rules of `NalTrack` (LOC §2.1.3–2.1.4).

## Plan

`VideoPayload` also gives a bare keyframe the parameter sets of the Video Config record; `NalTrack` does not. Decide whether every reader should do that.
