# JNA for the Android UniFFI Bindings (`moqwasm`)

**Status:** Accepted (2026-12-28)

## What

Add JNA 5.19.1 (`net.java.dev.jna:jna:5.19.1@aar`) to the `moqwasm` Android library and keep it and the generated bindings in the consumer ProGuard rules.

## Context

UniFFI 0.33's generated Kotlin bindings load the Rust library and call its exported C ABI through JNA (`com.sun.jna.Native.register`, `Structure`, `Callback`). The generator does not emit an alternative JNI bridge and the generated bindings are the public API ([uniffi.md](uniffi.md), [mobile/sdk.md](../mobile/sdk.md)). Android needs the `@aar` artifact for `libjnidispatch.so`.

## Alternatives

- **Hand-written JNI for every generated function:** Replaces the generator's reflection code and must be kept in step with UniFFI's ABI; far more code for no callers.
- **Rewrite generated Kotlin calls to `android.content.pm`/JNI helpers:** Still needs a Java binding layer and changes generated output in many places.
- **Use only the JNA jar:** Has no Android native dispatcher.

## Decision

Use the JNA `@aar` as an `api` dependency of `moqwasm` and keep `com.sun.jna.**`, `com.nttcom.moqwasm.ffi.**`, `com.nttcom.moqwasm.internal.NativeInit` and `org.rustls.platformverifier.**` in `consumer-rules.pro`. The Kotlin SDK does not expose JNA types; the dependency is there for the generated bindings.

## Usage

- **`moqwasm`** (2026-12-28): `implementation`/`api` dependency in `sdk/kotlin/moqwasm/build.gradle.kts`; R8 consumer rules in `sdk/kotlin/moqwasm/consumer-rules.pro`. The minified `testapp` release build connects to a relay to prove the rules.
