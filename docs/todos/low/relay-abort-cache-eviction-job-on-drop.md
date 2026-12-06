# [XS] Abort the cache eviction job when `RelayServer` drops

Next: in `services/relay/src/modules/data_plane/cache/eviction_job.rs:7`, wrap the spawned task in a struct that aborts on `Drop`, like `DiskCacheTask` and `WatchedNamespaceJob`.

## Goal

A dropped `RelayServer` stops all its background jobs. Today the eviction job keeps running, which leaks one task per relay in tests (production exits the process).
