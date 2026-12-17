# Contributing

Thanks for contributing to moq-wasm. Read this page, [AGENTS.md](AGENTS.md), and the rules it links before opening a pull request.

## Setup

The `nix develop` shell provides the pinned Rust toolchain (1.100.0), Node.js 24, wasm-pack, ffmpeg, GStreamer, and `pkg-config`. Outside Nix, install those prerequisites yourself; Python work also needs `uv`.

```shell
nix develop
npm ci
```

`cargo build` builds the default workspace members (protocol crates, SDKs, services, and Rust examples). Some crates need GStreamer, and Python extension builds need a Rust toolchain and C compiler; see the README of the package you change.

## Build, test, and lint

Run the checks for every area you touch. The full command list lives in [AGENTS.md](AGENTS.md#5-commands).

| Area | Command |
| --- | --- |
| Rust build | `cargo build` |
| Rust tests | `cargo test` (or `cargo test -p <package>`) |
| Rust lint | `cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo fmt --all -- --check` |
| wasm32 lint | `cargo clippy -p wasm -p moqt -p broadcast -p telemetry -p telemetry-report -p mediapack -p msf -p noise-suppressor --target wasm32-unknown-unknown -- -D warnings` |
| Browser unit tests | `npm test --workspaces` |
| JavaScript formatting | `npx --prefix examples/browser prettier --check "examples/browser/**/*.{js,jsx,ts,tsx,json,css,md}" "sdk/js/**/*.{js,ts,json,css,md}" --ignore-path .gitignore --ignore-path examples/browser/.prettierignore --ignore-path sdk/js/.prettierignore` |
| Wasm / JS SDK build | `npm run wasm -w moq-wasm && npm run build -w moq-wasm` |
| Python checks | `cd sdk/python && uv run pyright && uv run pytest` |
| Console web | `npm --prefix services/console/web run format:check && npm --prefix services/console/web run lint && npm --prefix services/console/web run build` |
| Repo rules | `git fetch origin master && .github/scripts/check-repo-rules.py "$(git merge-base origin/master HEAD)"` |
| Quint model sync | `.github/scripts/check-model-sync.py "$(git merge-base origin/master HEAD)"` |

- For `sdk/js` or `examples/browser` code changes, also run the SDK lint, promise lint, API check, and pack check listed in the [create-pull-request skill](.agents/skills/create-pull-request/SKILL.md).
- Python packages under `examples/python/<project>` run `uv run pytest` in their own directory.
- E2E suites and the two-relay topology are documented in [tests/README.md](tests/README.md).

## Pull requests

1. Branch from `master` and keep one logical change per commit. Use English Conventional Commits (`type(scope): description`), e.g. `fix(relay): ...` or `docs(contributing): ...`.
2. Follow [.agents/rules/coding-style.md](.agents/rules/coding-style.md) and [.agents/rules/testing.md](.agents/rules/testing.md). Add or update tests for behavior changes.
3. Update design docs in the same change when you alter module boundaries, runtime flow, or invariants: see [docs/architecture/README.md](docs/architecture/README.md). Update Quint models when you change modeled states or transitions, and resolve TODOs in [docs/todos/](docs/todos/README.md) when the change resolves them.
4. Run the relevant build, test, and lint commands above. Formatting and lint checks run in CI; generated SDK artifacts and `CHANGELOG.md` files are updated only by release PRs.
5. Push and open a ready pull request against `master` with a Japanese title (`type(scope): ...`) and body following [.github/pull_request_template.md](.github/pull_request_template.md). Keep sections short, state the commands you ran, and fill release-note sections only for user-visible SDK changes.
6. Never mention private repositories or internal trackers in code, docs, commits, or PRs.

The [create-pull-request skill](.agents/skills/create-pull-request/SKILL.md) lists the full review, comment, and lint steps expected before posting a PR.
