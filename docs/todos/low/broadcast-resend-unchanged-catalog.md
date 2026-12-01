# [S] Decide who keeps an unchanged catalog available to a late viewer

Next: check in the relay's eviction (`services/relay/src/modules/data_plane/cache/eviction_job.rs:16`) whether a live track's newest object survives `RELAY_CACHE_TTL_SECS`; if it does, measure whether a viewer joining later still gets the catalog once `CatalogRefreshTask` (`crates/broadcast/src/relay_connection/catalog_refresh_task.rs:10`) stops resending.

## Goal

One side owns keeping the catalog joinable: the publisher resending it, or the relay keeping it.
Today the relay evicts by a fixed TTL (60 s) and the publisher resends the same catalog at least every 30 s.

## Plan

draft-ietf-moq-msf-02 §5 allows the resend ("after a period of time has passed such that the catalog object might fall out of cache"), so this is a design choice, not a bug.
Open: whether the relay should honour MAX_CACHE_DURATION (draft-18 §12.3) instead of one TTL for every track.
