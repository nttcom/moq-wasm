# [L] Support the moqt client on ESP32-P4 (M5Stack Tab5)

Next: check that a Tab5 board is available and that a task needs it. Then, on the board, check the chip revision (the spike built for v3.01+), Wi-Fi handshake time, then CPU and heap while publishing one audio track. To add support before that, start with the hard-coded provider at `crates/moqt/src/modules/transport/crypto_provider.rs:7`.

## Goal

A `riscv32imafc-esp-espidf` build of `moqt` publishes and subscribes on real hardware, with certificate verification on. A 2026-12-25 spike (ESP-IDF 5.5.7, Rust 1.100.0 `-Zbuild-std`, `--cfg espidf_time64`) did one QUIC object round trip in Espressif QEMU: 2.18 MB firmware (size-optimized), 64 KB main stack (about 53 KB used).

## Plan

`moqt`, gated to espidf: ring instead of aws-lc-rs (`aws-lc-sys` failed to build; loses X25519MLKEM768), `portable_atomic::AtomicU64`, tokio without `full`, no `prefer-post-quantum`.
Patch or upstream: `quinn-udp` (use `fallback.rs`, fix its `send` return type; no GSO or ECN), `ring` (espidf RNG, `OPENSSL_32_BIT` on RV32), `kio` (`portable_atomic`).
Open: give up the post-quantum key share on ESP? Unverified: Wi-Fi through the ESP32-C6, speed, camera and H.264 encoder, root certificates and clock sync.
