# [S] Select Python, deploy, and sdk-package jobs by the Cargo.lock packages they build

Next: in the `sdk_package` case of `.github/workflows/lint.yml:99`, drop `Cargo.lock` and select the job with `.github/scripts/cargo-lock-changes.py` as `.github/workflows/e2e.yml` does.

## Goal

A release PR that bumps only an unrelated crate (for example `gst-plugin-moqt`) skips the `sdk-package` lint job, `python.yml`, and `deploy.yml`. E2E already does; these still run on any `Cargo.lock` change.

## Plan

`python.yml` and `deploy.yml` filter with `on.paths` only, so each needs a `changes` job (with `list-changed-files`) before the helper can gate it.
