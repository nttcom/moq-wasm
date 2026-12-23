# [XS] Cache the build that the console E2E job runs

Next: change `cargo build -p console` at `.github/workflows/e2e.yml:440` to `cargo build -p console -p relay -p recorder -p bot-dispatcher`, the call in `tests/browser-e2e/run-console-e2e.mjs:63`.

## Goal

`console_e2e` restores its dependencies from the shared cache. The comment above the cache job says a build must match exactly, because features are resolved per call; the console one does not, so the job can recompile on every run. Compare the job's build time before and after.
