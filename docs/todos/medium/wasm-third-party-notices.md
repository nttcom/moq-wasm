# [M] List every crate and npm package bundled into the moq-wasm tarball in its notices

Next: run `cargo tree -p wasm --target wasm32-unknown-unknown -e normal --prefix none` and compare it with `sdk/js/js/THIRD_PARTY_NOTICES.md:1`.

## Goal

The tarball ships `moqt_bg.wasm` and the worker bundles built from MIT/Apache crates and npm packages, but `THIRD_PARTY_NOTICES.md` lists only the crates in `noise_suppressor.wasm`.
Done when the release build generates the notices for every bundled crate and package, and `check:pack` fails if one is missing.
