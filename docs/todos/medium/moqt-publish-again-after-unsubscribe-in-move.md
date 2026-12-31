# [S] Do not publish again to a new server that unsubscribed during the move

Next: give an UNSUBSCRIBE that waits for the commit (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:588`) the generation of the connection it came from, not the one before the commit (`control_plane/handler/unsubscribe_handler.rs:18`).

## Goal

A server that refused a track gets no second PUBLISH for it. Today the next `OriginalPublisher::publish` sends one, because the outlet counts as released on an older connection (`domains/original_publisher.rs:665`).
It needs the previous server to have unsubscribed too, or a reconnect after a loss, and the application to call `publish` again. Seen with throwaway tests.
