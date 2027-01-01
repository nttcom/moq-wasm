# CI ideas

## One place for each tool version

- **Now**: the workflows in `.github/workflows/` name the Node version in 6 places, the uv version in 6 and the Rust version in more than 10. The Dockerfiles, two container images in `lint.yml` and `flake.nix` name them again. `rust-toolchain` holds the Rust version, but the workflows repeat it. #3302 made them equal, and no check keeps them so.
- **Cost**: an update touches many files, and a missed one builds with another version without an error.
- **Cleaner**: a `.nvmrc` that `setup-node` reads, and local composite actions, like `.github/actions/setup-wasm-pack`, that set up uv and Rust. For the Dockerfiles and container images, which cannot read those files, a check in `.github/scripts/check-repo-rules.py` compares the versions.
- **Size and risk**: S. The workflows' path filters must list the new files. How Dependabot updates a version in a composite action is *unverified*.

## One Rust function finder in the rule checker

- **Now**: `.github/scripts/check-repo-rules.py` finds Rust functions twice: `rust_functions` matches braces in the masked source, and `functions` reads the indentation for Rust and TypeScript, and uses `ast` for Python.
- **Cost**: a signature that one of them misses must be fixed and tested separately. #3300 fixed an array type in a signature.
- **Cleaner**: the copied-function check takes its Rust functions from `rust_functions`, and `functions` keeps the other languages.
- **Size and risk**: S. The bodies compared must stay the same, or existing copies appear as new ones.

## List the live-viewer specs once

- **Now**: the `live_viewer_e2e` matrix in `.github/workflows/e2e.yml` names each spec file of its rows. `tests/browser-e2e/run-live-viewer-e2e.mjs` runs the whole directory by default (#3380), but CI always passes the list. `BROWSER_JOBS` in `.github/scripts/test_e2e_filter_paths.py` lists the same files again, and its tests fail when a spec is missing from either list.
- **Cost**: small. A new spec has to be added in two places, and the tests catch a forgotten one.
- **Cleaner**: one directory of specs per row, so that the row and the table name the directory.
- **Size and risk**: S. The SRT row runs two specs of the RTMP row again, so those two need a directory of their own.
