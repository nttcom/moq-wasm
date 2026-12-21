# RustCrypto `aes-gcm`, `hkdf`, and `sha2` for MoQT Secure Objects

**Status:** Accepted (2026-12-21)

## What

`crates/secure-objects` uses the RustCrypto crates `aes-gcm` (0.10), `hkdf` (0.12), and `sha2` (0.10) — plus `zeroize` (1.9) for key erasure on drop — to implement `AES_128_GCM_SHA256_128` (`0x0004`) authenticated encryption and HKDF-SHA256 key/salt derivation per `draft-ietf-moq-secure-objects-01` across all targets (native and `wasm32-unknown-unknown`).

All four crates already exist in `Cargo.lock` transitively:
- `aes-gcm 0.10.3` via `srt-protocol` (`services/ingest-gateway`); `aes-gcm 0.11.1` also appears via `rustrtc` (`services/sip-gateway`).
- `hkdf 0.12.4` via `elliptic-curve` → `p256` → `rustrtc` (`services/sip-gateway`).
- `sha2 0.10.9` via `p256` → `rustrtc` (`services/sip-gateway`); `sha2 0.9.9` (`rml_rtmp`) and `sha2 0.11.1` (`rsipstack`, `rustrtc`) also appear.
- `zeroize 1.9.1` via `aws-lc-rs`, `rustls`, and `generic-array` (`aead 0.5` / `digest 0.10`).

Pinning `aes-gcm 0.10`, `hkdf 0.12`, and `sha2 0.10` keeps one consistent RustCrypto trait generation (`digest 0.10` / `aead 0.5`) and adds no new crates to `Cargo.lock`.

## Context

`crates/secure-objects` is linked by `crates/broadcast`, which compiles for both native targets (`sdk/rust`, `sdk/python`, services) and `wasm32-unknown-unknown` (`sdk/js/wasm`). E2EE requires AES-128-GCM and HKDF-SHA256 on every target with identical byte-for-byte behavior, constant-time tag verification, and no C toolchain requirement on `wasm32`.

The workspace's primary crypto library is `aws-lc-rs` ([aws-lc-rs.md](aws-lc-rs.md)), which covers TLS and server-side crypto on native builds, but does not build for `wasm32-unknown-unknown`.

## Alternatives

- **`aws-lc-rs` (native) + a separate `wasm32` backend**: `aws-lc-rs` compiles C/assembly via `aws-lc-sys` and does not support `wasm32-unknown-unknown`. Splitting native and `wasm32` onto two cryptographic implementations duplicates AEAD/HKDF glue, creates target-specific divergence risk, and requires maintaining two code paths for a single cipher suite.
- **`ring`**: Does not support `wasm32-unknown-unknown` (C/assembly), lacks ML-KEM for TLS (previously removed from the workspace in favor of `aws-lc-rs`), and re-introduces a second native C crypto stack without solving browser builds.
- **WebCrypto (`SubtleCrypto`) called from JS or `web-sys`**: Async-only (`Promise` per frame), browser-only (cannot run in native `sdk/rust` or `sdk/python`), forces async boundaries into pure object protection and crosses JS/WASM FFI twice per 20 ms audio frame and 30 fps video frame, and splits key handling between JS and Rust.
- **The `sframe` crate**: Implements RFC 9605 SFrame framing (wire SFrame header, SFrame varints, SFrame HKDF labels `"SFrame 1.0 Secret ..."`), not `draft-ietf-moq-secure-objects-01` (MoQT `0x0B` Immutable Properties, `0x0A` Encrypted Properties List, `SECURE_OBJECT_AAD` with `Publisher Priority`, and `"MOQ 1.0 Secure Objects Secret key "` / `"MOQ 1.0 Secret salt "` labels). Using it would still require re-implementing all framing, AAD, and key derivation while pulling an extra dependency and mismatched crypto backend.

## Decision

Use pure-Rust RustCrypto `aes-gcm` (0.10), `hkdf` (0.12), and `sha2` (0.10) directly in `crates/secure-objects` as one unified code path on every target (`native` and `wasm32-unknown-unknown`).

This is an explicit, scoped exception to [aws-lc-rs.md](aws-lc-rs.md) driven by the `wasm32-unknown-unknown` target requirement; TLS and native-only server crypto continue to use `aws-lc-rs`. `aes-gcm` uses hardware AES-NI / ARMv8 CE automatically on native x86_64/aarch64 CPUs via `cpufeatures` and constant-time software AES + GHASH on `wasm32`, needs no C toolchain, and keeps `secure-objects` synchronous and pure.

## Usage

- **`secure-objects`** (2026-12-21): `AES_128_GCM_SHA256_128` (`0x0004`) AEAD encryption/decryption (`aes-gcm`), HKDF-SHA256 key and salt derivation (`hkdf`, `sha2`), and zeroization of `TrackBaseKey` and derived salts on drop (`zeroize`) across native (`sdk/rust`, `sdk/python`, `crates/broadcast`) and `wasm32-unknown-unknown` (`sdk/js/wasm`).

## Consequences

- **One code path everywhere**: Native and `wasm32` run identical cryptographic logic and share the same unit tests, Appendix B test vectors, and `proptest` suites.
- **WASM bundle size**: Pure-Rust `aes-gcm` + `hkdf` + `sha2` adds a modest footprint to `moq-wasm` (exact delta to be measured once linked) with zero JS interop per frame.
- **Scoped crypto exception**: Native binaries that link both `moqt` (TLS via `aws-lc-rs`) and `broadcast` (`secure-objects` via RustCrypto) link both libraries; no other crate should add RustCrypto primitives where `aws-lc-rs` suffices on native-only targets.
