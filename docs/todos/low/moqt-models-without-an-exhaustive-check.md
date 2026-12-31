# [S] Check every Quint model exhaustively in CI

Next: add `// expect: ok` before the module of `egress_scheduler.qnt` (`docs/architecture/relay/models/`); its `safety` holds over 3.6 million states (TLC, 2027-01-01).

## Goal

`check.sh` skips a model without an `// expect:` line, so CI replays such a model on the code but never checks its `safety`. Seven relay models and `docs/architecture/robotics/models/arbiter.qnt` have none.

## Plan

Try TLC on each. One whose states do not end needs smaller constants or a step limit.
