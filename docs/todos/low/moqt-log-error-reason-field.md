# [S] Log a MoQT error's reason as `error_reason`

Next: rename the `reason_phrase` log field in `crates/moqt/src/modules/moqt/version.rs:646` and in the `*_ERROR received` events under `domains/`.

## Goal

One search on `error_reason` finds the reason of every rejected request. `.agents/rules/log-fields.md` lists that name and the relay uses it (`services/relay/src/modules/control_plane/sequences/subscribe.rs:682`), but the `*_ERROR` events of `moqt` use `reason_phrase`, which is not listed. `repo-rules` checks new lines only.

## Plan

Saved searches and dashboards that read `reason_phrase` need the new name at the same time.
