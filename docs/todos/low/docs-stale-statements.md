# [XS] Correct two stale statements in the architecture docs

Next: restore the row `docs/architecture/moq-wasm/sdk.md:18` to ``| Namespace lifecycle | `watch_broadcasts` | Custom loops in `ingest-gateway` / `live-translate` |`` and delete line 19.

## Goal

- The table in `moq-wasm/sdk.md` is readable. The `AnnexBSplitter` description was pasted into that row; move it to the part on media publishing.
- `docs/architecture/moqt/models/namespace_subscription.qnt:30` cites `namespace_subscriptions.rs:103-106`; name `advertise_namespace` without lines.
