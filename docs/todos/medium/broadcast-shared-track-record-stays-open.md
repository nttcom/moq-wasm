# [S] Finish the stream records of every broadcast that shares a released track

Next: decide how `RelayEvents::handle` in `crates/broadcast/src/relay_connection.rs` reaches the other broadcasts of the namespace on the session.

## Goal

Two `Broadcast`s of one namespace with the same track name (a replacement made before the old one is dropped) both close their record on `UNSUBSCRIBE`. Today only the first handler that serves the track does.
