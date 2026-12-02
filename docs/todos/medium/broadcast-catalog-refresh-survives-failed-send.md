# [S] Keep refreshing catalogs after one catalog send fails

Next: in `CatalogRefreshTask::refresh` (`crates/broadcast/src/relay_connection/catalog_refresh_task.rs:45`), decide what a failed `catalog.send` should do instead of `return`, which ends the refresh of every namespace for the rest of the session.

## Goal

A relay refusing one PUBLISH (sent from `CatalogTrack::send` before the catalog is written) does not stop the 30 s catalog resend of that namespace or any other.
Today the task logs `catalog refresh stopped` once and never resends, so a late viewer depends on the relay's cache or a FETCH to the publisher for the catalog.
