---
name: todo-start
description: Work on, finish, or drop a TODO from docs/todos/ and delete it in the same PR.
---

1. Read `docs/todos/README.md`. Target the given TODO, or propose the top item in `high/`.
2. Check open PRs, active branches/threads, and `master` before starting; if already fixed or obsolete, propose deleting or rewriting the TODO and stop.
3. For bulk/parallel TODO work, classify candidates into needs-decision, waiting-external, flaky, or overlapping; ask all needs-decision items in one batch (reason, current problem, options A/B), and keep one TODO per PR.
4. Do the work, verify any new regression test fails when the fix is reverted, delete the TODO file, and update stale docs (`architecture.md`, ADRs, READMEs) in the same PR.
