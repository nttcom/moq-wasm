# `rustls-platform-verifier` for iOS and Android Certificate Checks (`moqt`)

**Status:** Accepted (2026-12-28)

## What

Add `rustls-platform-verifier` 0.7.1 as a dependency of `moqt` on `target_os = "ios"` and `target_os = "android"` only. On those targets `CertificateVerification::NativeRoots` builds the `rustls` client config with `BuilderVerifierExt::with_platform_verifier()` and the crate's `default_crypto_provider()`. Every other target keeps loading `rustls-native-certs`, which is now a dependency only of those targets.

## Context

`rustls-native-certs` reads well-known CA files, and iOS and Android have none. iOS keeps its trust store in Security.framework, and Android keeps it in the system Trust Manager behind the JVM. `rustls-platform-verifier` asks the operating system to verify the server chain, so the app trusts any CA the OS lets the app trust and follows the same policy as its other TLS clients. The crate is already in `Cargo.lock` at version 0.7.1 through `quinn`'s `platform-verifier` feature.

On Android the crate needs handles to the JVM and an application `Context` before the first verification. The application calls one of `rustls_platform_verifier::android::init_with_env`, `init_with_refs` or `init_with_runtime` once before its first connection, as the Kotlin SDK is designed to ([mobile/sdk.md](../mobile/sdk.md)). `moqt` does not call it because it has no Android context. In 0.7.1 `Verifier::new` returns `Ok` without touching the JVM; the first certificate check reaches `android::global()`, whose `expect` panics when none of the `init_*` functions ran. The crate has no way to query initialization, so `moqt` cannot turn that panic into an error; the required call is documented on `CertificateVerification::NativeRoots`.

## Alternatives

- **Keep `rustls-native-certs`:** Finds no roots on iOS or Android, so every `NativeRoots` connection fails there.
- **Bundle `webpki-roots` or ship a CA file:** Ignores any CA the OS lets the app trust, and needs an app release to update the roots.
- **Write platform verifiers in `moqt`:** Duplicates the Security.framework and JNI trust-manager code this crate already maintains.
- **Use `rustls-platform-verifier` on every target:** Changes root loading on the servers and desktops that already use `rustls-native-certs`, and adds platform dependencies to builds that do not need them.

## Decision

Use `rustls-platform-verifier` 0.7.1 on iOS and Android. It shares the workspace's `rustls` 0.23 and `default_crypto_provider` (`aws-lc-rs`, see [aws-lc-rs.md](aws-lc-rs.md)).

## Usage

- **`moqt`** (2026-12-28): `sdk/mobile` makes the init call for Android: its `NativeInit` JNI function calls `rustls_platform_verifier::android::init_with_env`, and the Kotlin SDK's `MoqInitProvider` calls it with the application context at app start.
- **`moqwasm`** (2026-12-28): The Kotlin SDK carries a copy of `CertificateVerifier.kt` from rustls-platform-verifier 0.7.1 (the component `rustls-platform-verifier-android` 0.2.0 versions), with its MIT notice, and keeps it out of R8. The component is on no public Maven repository and a library AAR cannot contain another AAR, so a copy is what lets the SDK's AAR work on its own. Update the copy when `rustls-platform-verifier` is upgraded.
