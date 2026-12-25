# [XS] Unsubscribe a track the MP4 recorder stops following

Next: call `relay::unsubscribe` where `follow_catalog` drops `tracks.video` and `tracks.audio` (`services/recorder/src/recorder.rs:466`).

## Goal

A track the catalog no longer lists, but the publisher keeps, is unsubscribed. Dropping a `relay::Track` sends no UNSUBSCRIBE, so it keeps arriving, and listing it again subscribes it a second time.
