# [S] Use one version of uv, Node and Rust across CI, images and Nix

Next: raise `version: 0.13.4` of `setup-uv` (six places in `.github/workflows/`) to the 0.14.0 of `examples/python/Dockerfile:1`, with its checksum.

## Goal

CI tests with the versions that the images and developers use, and `deploy.yml` caches npm again.

- Node: CI 22.23.4, images 22.23.5, `flake.nix:56` 24.
- Rust: `.github/workflows/deploy.yml:108` installs `stable`, but `rust-toolchain` pins 1.100.0, so the build does not use what the step installs. Line 123 turns off the npm cache because of "no lockfile at repo root", but `package-lock.json` is there.
