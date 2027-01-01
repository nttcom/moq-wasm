# [M] Rejoin the open group after a reconnect

Next: have `crates/moqt/src/modules/moqt/domains/session/migration_task.rs:1196` keep the open group of a published track on the new connection, which now asks for `NextGroupStart`.

## Goal

A published track that stays in one group (chat, event timelines) delivers live again after a reconnect. Today none of its later objects are sent: 20 of 20 writes returned `NotSent`, with no error.
