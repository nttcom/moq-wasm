# [M] Publish tracks when the catalog's track list changes, not on every catalog send

Next: split `CatalogTrack::send` (`crates/broadcast/src/relay_connection/catalog_track.rs:55`): it calls `publish_track` for every non-CMAF track (`:72`) before it writes the catalog, and `CatalogRefreshTask` calls it at least every 30 s (`catalog_refresh_task.rs:45`).

## Goal

A catalog refresh writes the catalog only. PUBLISH is sent when a track is added and when the session moves to a new connection.

## Plan

The repeated call is why `Origin` keeps `OutletState::Released` (`crates/moqt/src/modules/moqt/domains/origin.rs:248`): without it a refresh would PUBLISH a track again within 30 s of the relay's UNSUBSCRIBE. That mark caused `high/moqt-publish-again-on-new-connection.md`.
With the split, `publish` need not remember an UNSUBSCRIBE, and an explicit `publish` is never dropped silently.
