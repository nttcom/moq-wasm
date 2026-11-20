# pkg-config for locating OpenJPH

## Status

Accepted

## Date

2026-11-20

## What

Add `pkg-config` as a build dependency of `transcode`, behind its `htj2k`
feature, to find the OpenJPH headers and library and to check its version.

## Context

`transcode::htj2k` links the system OpenJPH (see [openjph.md](openjph.md)),
installed under different prefixes by Homebrew and Linux distributions.
OpenJPH installs an `openjph.pc` file.

## Alternatives

- An environment variable naming the prefix. Works anywhere, but every
  developer and CI job must set it.
- `system-deps`. Declares the requirement in `Cargo.toml` metadata, which is
  more than one library needs.

## Decision

Use `pkg-config`, already in `Cargo.lock`, and require OpenJPH 0.33 or later.

## Consequences

### Positive

- Homebrew and distribution installs are found without configuration, and an
  older OpenJPH fails the build with a clear message.

### Negative

- Building `transcode` with its `htj2k` feature needs the `pkg-config` tool
  installed.
