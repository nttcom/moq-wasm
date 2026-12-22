# `actionlint` for GitHub Actions Workflows (CI)

**Status:** Accepted (2026-12-22)

## What

Run `actionlint` 1.7.12 ([rhysd/actionlint](https://github.com/rhysd/actionlint)) in an `actionlint` job in `.github/workflows/lint.yml` on every `lint.yml` run. The job uses the release binary pinned by version and SHA-256, and keeps `shellcheck` from the runner enabled for `run:` blocks.

## Context

`.github/workflows/e2e.yml` stopped parsing after a change removed a YAML anchor definition. The run failed in 0 s and no PR check showed it, so E2E silently did not run on several merged PRs.

## Alternatives

- **YAML parse check only:** Catches broken YAML syntax such as missing anchors, but does not check GitHub Actions syntax or run `shellcheck` on `run:` blocks.
- **Third-party action wrapping `actionlint`:** Adds a third-party GitHub Action dependency instead of running the release binary pinned by version and SHA-256.
- **Nothing:** Broken workflow files can still fail in 0 s without appearing as a PR check, leaving workflows silently skipped.

## Decision

Add an `actionlint` job to `.github/workflows/lint.yml` using the `actionlint` 1.7.12 release binary pinned by version and SHA-256, with `shellcheck` from the runner enabled for `run:` blocks.

## Consequences

- **Positive:** Workflow parse errors, GitHub Actions syntax mistakes, and `shellcheck` issues in `run:` blocks fail the `actionlint` check on every `lint.yml` run.
- **Negative:** If `.github/workflows/lint.yml` itself is broken, the job does not run.
- **Negative:** Runtime failures (permissions, secrets, commands) are not detected.
- **Negative:** New GitHub Actions syntax or runner labels may need a version bump.

## References

- [rhysd/actionlint](https://github.com/rhysd/actionlint)
