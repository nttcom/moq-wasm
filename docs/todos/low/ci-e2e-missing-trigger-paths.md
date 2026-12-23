# [XS] Start the E2E workflow for every file its jobs select on

Next: add `package.json`, `package-lock.json` and `.cargo/config.toml` to `on.pull_request.paths` in `.github/workflows/e2e.yml:5`.

## Goal

A PR that changes only one of these files runs the suites that the `changes` job selects for it. Today the workflow does not start.
