# `tikv-jemallocator` as the Relay's Allocator

**Status:** Accepted (2027-01-01)

## What

Add `tikv-jemallocator` (jemalloc 5.4) as a dependency of `relay`. The relay binary sets it as its global allocator, with jemalloc's background threads enabled by default.

## Context

The relay allocates and frees for every object it forwards, on many Tokio workers, so the allocator is a visible part of its CPU time. On the [relay benchmark](../../performance/relay/changes.md) (5 runs each, same relay code, on top of the `dist` profile), jemalloc used 5–9% less CPU per delivered object than glibc `malloc`, except with few large objects, where nothing changed, and 4–14% more RSS.

## Alternatives

- **glibc `malloc`:** No dependency and less RSS, at the higher CPU cost above.
- **mimalloc:** Similar RSS to jemalloc, and 2–3% slower in an earlier session of the same benchmark.

## Decision

Set the allocator in `services/relay/src/main.rs` only, so the `relay` library, its integration tests, and every other crate keep the system allocator. Enable the `background_threads` feature, which returns memory freed after a peak to the OS while the relay is idle. No other tuning.

MSVC targets keep the system allocator, because jemalloc does not support them. Apple and Windows targets run without background threads.

## Consequences

- The relay uses more RSS.
- `tikv-jemalloc-sys` compiles jemalloc from C sources, so building the relay needs `make` besides a C compiler.
- jemalloc takes the page size of the build host: a Linux arm64 binary built with 4 KiB pages does not run on a kernel with larger pages.
- `_RJEM_MALLOC_CONF` changes jemalloc options at run time. The symbols are prefixed, so `MALLOC_CONF` is not read, and C libraries keep the system `malloc`.
- The crates are MIT or Apache-2.0, and jemalloc is BSD-2-Clause.

## Usage

- **`relay`** (2027-01-01): the relay binary, as above.
