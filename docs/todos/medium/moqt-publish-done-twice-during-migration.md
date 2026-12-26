# [S] Report one PublishDone when both servers end a subscription before the move commits

Next: reproduce with both servers sending PUBLISH_DONE after the new SUBSCRIBE_OK, before the commit (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:284`).

## Goal

A session following GOAWAY raises one `PublishDone` per subscription. Today the old connection's is forwarded as it arrives and the new one's is deferred and forwarded after the commit.
Found by reading.
