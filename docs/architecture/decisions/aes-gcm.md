# RustCrypto `aes-gcm`, `hkdf`, and `sha2` for MoQT Secure Objects

**Status:** Accepted (2026-12-21)

## What

`crates/secure-objects` uses RustCrypto `aes-gcm` (0.11), `hkdf` (0.12), and `sha2` (0.10) — plus `zeroize` (1.9) for key erasure on drop — to implement `AES_128_GCM_SHA256_128` (`0x0004`) AEAD and HKDF-SHA256 key/salt derivation per `draft-ietf-moq-secure-objects-01` on native and `wasm32-unknown-unknown`.

All four crates are already in `Cargo.lock` transitively:
- `aes-gcm 0.11.1` via `rustrtc` (`services/sip-gateway`); `aes-gcm 0.10.3` also appears via `srt-protocol` (`services/ingest-gateway`).
- `hkdf 0.12.4` via `elliptic-curve` → `p256` → `rustrtc` (`services/sip-gateway`).
- `sha2 0.10.9` via `p256` → `rustrtc` (`services/sip-gateway`); `sha2 0.9.9` (`rml_rtmp`) and `sha2 0.11.1` (`rsipstack`, `rustrtc`) also appear.
- `zeroize 1.9.2` via `aws-lc-rs`, `rustls`, and `generic-array` (`aead 0.5` / `digest 0.10`).

`hkdf 0.12` and `sha2 0.10` share the `digest 0.10` trait generation; `aes-gcm 0.11` uses `aead 0.6`, but `cipher.rs` passes only byte arrays between them. All four crates are already in `Cargo.lock`.

## Context

`crates/secure-objects` is linked by `crates/broadcast`, which builds for both native targets (`sdk/rust`, `sdk/python`, services) and `wasm32-unknown-unknown` (`sdk/js/wasm`). E2EE needs AES-128-GCM and HKDF-SHA256 with identical byte-for-byte behavior, constant-time tag verification, and no C toolchain on `wasm32`.

The workspace's primary crypto library, `aws-lc-rs` ([aws-lc-rs.md](aws-lc-rs.md)), covers TLS and native server crypto but does not build for `wasm32-unknown-unknown`.

## Alternatives

- **`aws-lc-rs` (native) + a separate `wasm32` backend**: `aws-lc-rs` compiles C/assembly via `aws-lc-sys` and cannot target `wasm32-unknown-unknown`. Splitting targets duplicates AEAD/HKDF glue and maintains two crypto implementations for one cipher suite.
- **`ring`**: Compiles C/assembly (no `wasm32-unknown-unknown`), lacks ML-KEM for TLS, and adds a second native C crypto stack without solving browser builds.
- **WebCrypto (`SubtleCrypto`) via JS or `web-sys`**: Async-only (`Promise` per frame) and browser-only (unusable in native `sdk/rust` or `sdk/python`). Forces async boundaries into pure object protection, crosses JS/WASM FFI twice per 20 ms audio frame and 30 fps video frame, and splits key handling between JS and Rust.
- **The `sframe` crate**: Implements RFC 9605 SFrame framing (SFrame header, varints, `"SFrame 1.0 Secret ..."` HKDF labels), not `draft-ietf-moq-secure-objects-01` (`0x0B` Immutable Properties, `0x0A` Encrypted Properties List, `SECURE_OBJECT_AAD` with `Publisher Priority`, `"MOQ 1.0 Secure Objects Secret key "` / `"MOQ 1.0 Secret salt "` labels). Framing, AAD, and key derivation would still need to be rewritten.

## Decision

Use pure-Rust `aes-gcm` (0.11), `hkdf` (0.12), and `sha2` (0.10) directly in `crates/secure-objects` as one code path on native and `wasm32-unknown-unknown`, with the `aes-gcm` `zeroize` feature enabled.

This is a scoped exception to [aws-lc-rs.md](aws-lc-rs.md) for `wasm32-unknown-unknown`; TLS and native-only server crypto remain on `aws-lc-rs`. `aes-gcm 0.11` detects AES-NI / ARMv8 CE at run time on native x86_64/aarch64 (`aes 0.9` / `polyval 0.7` need no build-time cfg flags) and uses constant-time software AES + GHASH on `wasm32`; it needs no C toolchain and keeps `secure-objects` synchronous and pure. Its `zeroize` feature erases expanded AES and GHASH key material on drop.

## Usage

- **`secure-objects`** (2026-12-21): `AES_128_GCM_SHA256_128` (`0x0004`) AEAD (`aes-gcm` with `zeroize`), HKDF-SHA256 key/salt derivation (`hkdf`, `sha2`), and zeroization of `TrackBaseKey`, derived salts, and derived AES/GHASH key material on drop (`zeroize`) on native (`sdk/rust`, `sdk/python`, `crates/broadcast`) and `wasm32-unknown-unknown` (`sdk/js/wasm`).

## Consequences

- **One code path**: Native and `wasm32` run the same crypto code, unit tests, Appendix B vectors, and `proptest` suites.
- **WASM bundle size**: Pure-Rust `aes-gcm` + `hkdf` + `sha2` adds to the `moq-wasm` bundle and needs no JS interop per frame.
- **Scoped crypto exception**: Native binaries linking both `moqt` (TLS via `aws-lc-rs`) and `broadcast` (`secure-objects` via RustCrypto) link both libraries; native-only crates continue using `aws-lc-rs`.
