# Contributing

Thanks for contributing to moq-wasm. Read this page, [AGENTS.md](AGENTS.md), and the rules it links before opening a pull request.

## Setup

The `nix develop` shell provides the pinned Rust toolchain (`rust-toolchain`), Node.js, wasm-pack, ffmpeg, GStreamer, `pkg-config`, and `uv`. Outside Nix, install those prerequisites yourself. On macOS with Homebrew, rust-analyzer in VS Code may not find `pkg-config` or ffmpeg; set `PATH` and `PKG_CONFIG_PATH` in `rust-analyzer.cargo.extraEnv` in your user settings.

```shell
nix develop
npm ci
```

`cargo build` builds only the `default-members` in `Cargo.toml`. Packages that need GStreamer (for example `recorder`, `ingest-gateway`, `sip-gateway`, `sdk/gstreamer`) and `tests/*` are left out, so build them with `cargo build -p <package>`. Some crates need GStreamer, and Python extension builds need a Rust toolchain and C compiler; see the README of the package you change.

## Build, test, and lint

Run the checks for every area you touch: build, tests, Rust and wasm32 lint, JavaScript formatting, Python checks, repo rules, and Quint model sync. The commands are in [AGENTS.md §5](AGENTS.md#5-commands).

- For `sdk/js` or `examples/browser` code changes, also run the SDK lint, promise lint, API check, and pack check listed in the [create-pull-request skill](.agents/skills/create-pull-request/SKILL.md).
- Python packages under `examples/python/<project>` and `services/model-servers/<server>` run `uv run pytest` in their own directory.
- E2E suites and the two-relay topology are documented in [tests/README.md](tests/README.md).

## Pull requests

1. Branch from `master` and keep one logical change per commit. Use English Conventional Commits (`type(scope): description`), e.g. `fix(relay): ...` or `docs(contributing): ...`.
2. Follow [.agents/rules/coding-style.md](.agents/rules/coding-style.md) and [.agents/rules/testing.md](.agents/rules/testing.md). Add or update tests for behavior changes.
3. Update design docs in the same change when you alter module boundaries, runtime flow, or invariants: see [docs/architecture/README.md](docs/architecture/README.md). Update Quint models when you change modeled states or transitions, and resolve TODOs in [docs/todos/](docs/todos/README.md) when the change resolves them.
4. Run the relevant build, test, and lint commands above. Formatting and lint checks run in CI; `CHANGELOG.md` files are updated only by release PRs. A change to the JS SDK public API regenerates `sdk/js/api/*.api.md` with `npm run api:update -w moq-wasm` in the same PR.
5. Push and open a ready pull request against `master` with a Japanese title (`type(scope): ...`) and body following [.github/pull_request_template.md](.github/pull_request_template.md). Keep sections short, state the commands you ran, fill release-note sections only for user-visible SDK changes, and fill `運用者向けの注意` when operators of the services must act.
6. Never mention private repositories or internal trackers in code, docs, commits, or PRs.

The [create-pull-request skill](.agents/skills/create-pull-request/SKILL.md) lists the full review, comment, and lint steps expected before posting a PR.
