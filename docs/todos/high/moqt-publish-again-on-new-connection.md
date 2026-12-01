# [M] Publish a track again on a new connection after the previous relay unsubscribed from it

Next: make `OutletState::Released` (`crates/moqt/src/modules/moqt/domains/origin.rs:248`) end with the connection whose peer unsubscribed; it is keyed by `session_key` (`origin.rs:1175`), which outlives the connection, so `Origin::publish` (`origin.rs:525`) stays a no-op after a reconnect.

## Goal

After a reconnect or a GOAWAY move, a track the previous relay unsubscribed from is PUBLISHed on the new connection, also when the UNSUBSCRIBE arrives right after the GOAWAY, before the new connection exists.
On 2026-12-01 a draining relay sent GOAWAY and, 2 to 11 ms later, UNSUBSCRIBE for the four unwatched tracks of a moq-cli publisher (a5d91f58). The publisher reconnected 46 s later, sent PUBLISH_NAMESPACE and no PUBLISH, and its video stayed off the relay for 16 hours, until the process was restarted.

## Plan

A subscription belongs to one MoQT session (draft-22 §9.2: GOAWAY does not change subscription state, the subscriber unsubscribes each one), so an UNSUBSCRIBE says nothing about the next session. The relay's UNSUBSCRIBE of unwatched tracks on drain (`services/relay/src/modules/control_plane/sequences/drain_release.rs:11`) is correct and stays.
Open: narrow the mark, or stop `CatalogTrack::send` from calling `publish` on a refresh (`low/broadcast-catalog-send-publishes-tracks.md`), after which no mark is needed.
