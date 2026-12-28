# UniFFI for the iOS and Android Bindings (`mobile`)

**Status:** Accepted (2026-12-28)

## What

- Add `uniffi` (proc macros, `tokio` async support, `cli` behind the `bindgen` feature) to `sdk/mobile` to expose the Rust SDK to Swift and Kotlin through generated bindings.
- Add a small `uniffi-bindgen` binary target in `sdk/mobile` behind the `bindgen` feature; library builds of the phone libraries do not carry the generator.
- Generate Swift bindings in library mode from the built library and package the two iOS release libraries into `MoqWasmFFI.xcframework` (`sdk/mobile/build-xcframework.sh`).

## Context

The iOS and Android SDKs share sessions, broadcasts, catalogs, subscriptions and token refresh. The design puts this shared logic in Rust (`sdk/mobile`), on top of the Rust SDK (`moq-wasm`), and leaves capture, codecs and drawing to Swift and Kotlin ([mobile/sdk.md](../mobile/sdk.md)). `pyo3.md` rejected UniFFI because there was one target language; now there are two, and UniFFI generates both Swift and Kotlin from the same Rust interface.

## Alternatives

- **Hand-written C ABI with Swift and Kotlin wrappers:** Needs manual ownership, threads, error and async bridging for every object and method, and duplicates the interface in two languages.
- **Bindings only, one player per platform:** Rejected in the design; the player decisions and protocol stay in Rust and cross one FFI.
- **Dart on Rust directly:** Rejected in the design; `uniffi-dart` is experimental and capture, codecs and textures still need native code.
- **Per-platform runtime bridge over a local socket or JSON:** Adds a process and custom protocol, and cannot use the Rust SDK's async streams directly.

## Decision

Use UniFFI 0.33 with proc macros and no UDL:

- `#[derive(uniffi::Object/Record/Enum/Error)]` and `#[uniffi::export]` generate the metadata and scaffolding, and `uniffi::setup_scaffolding!()` initializes it.
- Exported async methods use `async_runtime = "tokio"`, so the futures run inside UniFFI's global tokio context even when the foreign runtime polls them.
- Foreign implementations use the `TokenRefresher` trait (`#[uniffi::export(foreign)]`), the only callback in the API. Every stream is a pulled object with `async fn next`, which avoids more callbacks and lets dropping the object unsubscribe. `MoqError` is a rich error so Swift and Kotlin receive every variant's fields; the callback fails with `TokenRefreshError`, a separate rich error because it fails one way.
- `uniffi/cli` is enabled only by the `bindgen` feature, so the `uniffi-bindgen` binary is built for host binding generation and not linked into the iOS or Android libraries.
- Bindings are generated in library mode from the release library; the build script writes the Swift file to `sdk/swift/Sources/MoqWasm/Generated/` and the XCFramework to `sdk/swift/build/`.
