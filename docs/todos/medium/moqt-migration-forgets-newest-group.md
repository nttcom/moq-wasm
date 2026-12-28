# [S] Keep the newest handed-out group across a connection that delivered nothing

Next: make `Connection::receiver_progress` (`crates/moqt/src/modules/moqt/domains/connection.rs:622`) return the larger of the receiver's `newest_group` and the `newest` its `GroupCutover` holds.

## Goal

A session that moves A → B → C, where B delivered nothing, hands no group to the application twice. Today B's receiver starts with `newest_group: None`, so the carried filter and C's cutover forget the groups A handed out, and a C that lags behind A delivers them again. Found by reading the code.
