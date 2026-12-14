# [XS] Narrow or remove broad `#[allow(...)]` attributes in `moqt`

Next: in `crates/moqt/src/modules/moqt/protocol.rs:13`, replace `#[allow(warnings)]` on `TransportProtocol` with a sealed supertrait (or `#[expect(private_bounds)]`) and narrow lines `:20`, `:30`, `:40` on `QUIC`, `NATIVE`, `BROWSER` to `#[allow(non_camel_case_types)]`.

## Goal

Compiler and clippy warnings are no longer masked on `TransportProtocol`, `QUIC`, `NATIVE`, `BROWSER`, and `Driver`.
`crates/moqt/src/modules/moqt/domains/session.rs:52-53` also uses `#[allow(dead_code)]` on `Driver`'s tuple fields (`ConnectionTasks`, `MigrationTask`) only because they are drop guards; struct variants with `_`-prefixed fields remove both attributes (matching `Live._tasks` in `migration_task.rs:123` and `WEB_SOCKET_ONLY` in `test_support.rs:336`).
