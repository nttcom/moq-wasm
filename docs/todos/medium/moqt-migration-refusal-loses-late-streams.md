# [S] Drain the streams of a subscription that ended as the new server refused it

Next: let `carry_subscription` return `Ends` when the previous PUBLISH_DONE is there too; the `biased` select takes the refusal first (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:1068`).

## Goal

No object PUBLISH_DONE counted is lost. When the new server's refusal and the old PUBLISH_DONE are ready together, the outcome is `Stays`, which does not wait for those streams: the old connection can close before they arrive.
Found by reading.
