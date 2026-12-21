# [XS] Stop the refused-groups migration test from panicking when A closes

Next: in `groups_the_cutover_refuses_do_not_keep_the_old_server_open` (`crates/moqt/src/modules/moqt/domains/session/migration_task.rs:1754`), end `keep_publishing` quietly when opening a stream on A fails instead of unwrapping in `open_subgroup`.

## Goal

The test fails with "closed by peer: 0" when A closes before `select!` sees `server_a.closed()`: the next `open_subgroup` on the closed connection panics first. Seen during the 2026-12-21 cargo-mutants run on moq-test; it should pass under load.
