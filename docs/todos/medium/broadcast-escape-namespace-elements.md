# [S] Join a broadcast's namespace as `client::Session` does

Next: build `namespace_path` with `moqt::namespace::join_namespace` in `crates/broadcast/src/relay_connection.rs:212`, or refuse elements with `/` or `%` in `Broadcast::new`.

## Goal

A broadcast whose namespace element holds `/` or `%` announces and publishes its catalog, or fails at once.
Today the origin keys its tracks by `namespace.join("/")`, but the PUBLISH_NAMESPACE, the catalog PUBLISH and the withdrawal on close go through `client::Session`, which refuses `/` and escapes `%` as `%25`.
