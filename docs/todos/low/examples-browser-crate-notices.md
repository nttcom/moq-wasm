# [S] Ship the bundled crates' notices with the deployed examples site

Next: have the `examples/browser` build copy the `THIRD_PARTY_NOTICES.md` that `sdk/js/js/scripts/third-party-notices.mjs` writes next to `examples/browser/public/THIRD_PARTY_NOTICES.md`, or append it there.

## Goal

The deployed examples site serves `moqt_bg.wasm` and `noise_suppressor.wasm` with the license of every crate built into them, as the npm tarball does.
Today its `public/THIRD_PARTY_NOTICES.md` covers only the Lucide icons.
