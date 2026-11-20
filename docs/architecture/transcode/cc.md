# cc for the OpenJPH shim

## Status

Accepted

## Date

2026-11-20

## What

Add `cc` as a build dependency of `transcode`, behind its `htj2k` feature, to
compile `shim/htj2k/encoder.cpp`, the C interface over OpenJPH's C++ API.

## Context

Rust cannot call a C++ API directly; OpenJPH exposes only classes. A small
C++ file that turns the encoder into four `extern "C"` functions must be
compiled with the crate (see [openjph.md](openjph.md)).

## Alternatives

- `cxx`. Generates both sides of a C++ bridge, but adds a code generator and
  a macro for four functions.
- `bindgen` over the C++ headers. Its C++ class support is partial and needs
  libclang at build time.

## Decision

Use `cc`, already in `Cargo.lock` through other crates, to compile the shim.

## Consequences

### Positive

- One build-time crate, no code generator.

### Negative

- The shim's C signatures and the Rust `extern` block are kept in step by
  hand.
