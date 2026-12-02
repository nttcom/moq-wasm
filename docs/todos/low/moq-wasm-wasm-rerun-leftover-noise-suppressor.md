# [XS] Make `npm run wasm` rerunnable

Next: find which step of `npm run wasm -w moq-wasm` leaves `sdk/js/js/pkg/noise_suppressor.wasm` where wasm-pack's wasm-opt picks it up.

## Goal

A second `npm run wasm -w moq-wasm` succeeds; today it fails with wasm-opt's "Bulk memory operations require bulk memory" until that file is deleted.
