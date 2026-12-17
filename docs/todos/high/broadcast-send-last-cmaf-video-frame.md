# [S] Send the last video frame of a CMAF track

Next: make `TrackPublisher::remove_track` (`crates/broadcast/src/track_publisher.rs:94`) send what `Fmp4TrackMuxer::finish` (`crates/mediapack/src/mp4/track_muxer.rs:101`) returns before it ends the track.

## Goal

A `_cmaf` video track carries every frame its LOC track carries, across a configuration change and at the end of the track.
Today the muxer holds each frame until the next one gives its duration, and no production code calls `finish`, so the held frame is never sent.
It is lost when a `VideoConfig` replaces the `CmafVideo` (`track_publisher.rs:114`, `rendition_track.rs:73`), in `remove_track`, and when the publish task ends.

## Plan

Give `CmafVideo` a `finish` that returns the held frame with its `held_group`: a held keyframe starts a group that is otherwise missing.
Open: `RenditionTrack` has no end call, so its last frame needs one or stays lost when the track is dropped.
