# [S] Keep a send in flight from reopening a released track's stream record

Next: make a test that releases the subscription between the write and `record_object` in `crates/broadcast/src/relay_connection.rs` (`BroadcastContext::send_object`).

## Goal

After `UNSUBSCRIBE`, `end_group` or `remove_track`, `streams()` has no open record for the group that ended. Found by reading code: `record_object` runs after the write returns, so it can open a record after `StreamLedger::finish` already ran.
