# [XS] Run the E2E jobs when crates/telemetry-report changes

Next: in `.github/workflows/e2e.yml:177`, replace `crates/client-telemetry/*` with `crates/telemetry-report/*`, and do the same in the nine other `case` patterns that name it.

## Goal

A pull request that changes only `crates/telemetry-report/src/lib.rs` runs the jobs that build the crate.
Today it triggers the workflow but selects no job. The `changes` script returned `false` for every output and `compose_suites=[]` on 2026-12-16.
#1643 replaced `crates/client-telemetry` with `crates/telemetry-report` and left the old name in the patterns.

## Plan

`sdk/js`, `sdk/python`, `sdk/rust` and `moq-cli` link the crate. `live_translate` builds `sdk/rust` and needs the new pattern too, although it never had the old one.
