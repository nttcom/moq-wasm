# [XS] Do not test an old relay image in local Compose suites

Next: in `tests/compose-relays.sh:50`, reuse `moqt-relay:local` only in CI, and otherwise run `docker compose build relay-common`.

## Goal

`tests/<suite>/run.sh` tests the checked-out relay. Today a local run reuses any existing image, however old, so a suite can pass or fail on code that is not in the worktree. CI pulls the right image first and is not affected.
