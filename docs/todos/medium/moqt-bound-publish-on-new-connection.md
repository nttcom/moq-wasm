# [XS] Bound the PUBLISH a migration sends again

Next: give `send_publish` in `migrate` (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:592`) the deadline the SUBSCRIBE_NAMESPACE and PUBLISH_NAMESPACE above it have (`retry_until(deadline, …)`, `:565` and `:577`).

## Goal

A relay that never answers a PUBLISH sent again does not hold the migration; the track is treated as for a rejected PUBLISH.

## Plan

Found by reading, not observed. On the GOAWAY path nothing bounds the wait; on the reconnect path only the 60 s `RECONNECT_LIMIT` around the whole attempt does (`:490`).
