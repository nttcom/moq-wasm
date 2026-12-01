# [S] Serve a SUBSCRIBE for a published track the relay no longer takes

Next: in `serve_subscribe` (`crates/broadcast/src/relay_connection.rs:541`), reject only a track the catalog no longer lists; today any track in `published_tracks` (`:77`), which is never cleared, is answered `TrackDoesNotExist` (`:562`) unless it is the catalog or a CMAF track.

## Goal

A relay that holds no PUBLISH of a LOC track the catalog lists gets the track by SUBSCRIBE.
On 2026-12-01 a relay forwarded a viewer's SUBSCRIBE for `video` and `video_timeline` every 30 s for hours and got `TrackDoesNotExist: video is neither the catalog nor a CMAF track of it`, while the SUBSCRIBE for `catalog` was served.

## Plan

The rejection is meant for a track removed from the catalog that the origin still holds (the comment on `published_tracks`), but `subscribable` (`:98`) asks whether the track is a CMAF track of the catalog, not whether the catalog lists it.
Open: ask the `Origin` whether a PUBLISH is established on this connection instead of keeping "PUBLISH was sent once" in `RelayState`.
