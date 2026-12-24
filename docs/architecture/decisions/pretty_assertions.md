# `pretty_assertions` for Model State Diffs

**Status:** Accepted (2026-12-24)

## What

`pretty_assertions` 1.4 provides an `assert_eq!` that prints a line diff of the two values. `quint-replay`, a dev-only crate, re-exports it for the model-based tests.

## Context

A model-based test that compares a whole state fails with two long `Debug` outputs on one line each, and the field that differs has to be found by eye.

## Alternatives

- **`std` `assert_eq!`:** No new crate, and no diff.
- **One `assert_eq!` per field:** Names the field, but a new field of the state is silently not compared.
- **`similar`:** A diffing library. The assertion macro and its formatting would be written here.

## Decision

Use `pretty_assertions`.
