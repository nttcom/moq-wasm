# `jni` for the Android Certificate Verifier Entry Point (`mobile`)

**Status:** Accepted (2026-12-28)

## What

Keep the `jni` 0.22.4 Rust crate as an Android-only dependency of `sdk/mobile`, with default features disabled, for the single JNI function `Java_com_nttcom_moqwasm_internal_NativeInit_init` that calls `rustls_platform_verifier::android::init_with_env` with the application `Context`.

## Context

`rustls-platform-verifier` on Android needs a `JNIEnv` and a global application context before the first certificate verification ([rustls-platform-verifier.md](rustls-platform-verifier.md)). The Kotlin SDK calls one native function from its init `ContentProvider` with the application context, so the Rust side needs to receive a `JObject` and work with the `jni` environment.

## Alternatives

- **`jni-sys` and raw JNI calls:** Needs manual lifetime, local/global reference and error handling; the crate is already used elsewhere in the workspace.
- **Pass the verifier through a C ABI callback:** Adds a second bridge beside UniFFI and has to carry the context across the FFI, which is outside the generated bindings.
- **Let the Kotlin verifier class do all TLS checks:** Duplicates the Rust verifier's hostname and signature checks and leaves the platform call without initialization.

## Decision

Use `jni` 0.22.4 with `default-features = false` on `target_os = "android"` in `sdk/mobile`. `sdk/mobile/src/android.rs` defines the single `extern "system"` function the Kotlin `NativeInit.init(context)` calls; JNA does not load or call this symbol, and the Kotlin ContentProvider calls `System.loadLibrary("moq_wasm_mobile")` first because JNI does not load the library itself.
