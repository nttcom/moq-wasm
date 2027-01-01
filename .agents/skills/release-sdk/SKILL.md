---
name: release-sdk
description: Release the browser (sdk/js), Python (sdk/python), or Rust (sdk/rust) SDK, each published as moq-wasm. Collects that SDK's リリースノート sections since its last tag into its CHANGELOG.md, picks the version, opens the release PR, and tags after merge to publish the GitHub Release.
---

# Release an SDK

One release covers one SDK. Ask which one if the user did not say.

| | Browser | Python | Rust |
| --- | --- | --- | --- |
| `<dir>` | `sdk/js` | `sdk/python` | `sdk/rust` |
| `<tag>` | `js-sdk-v<version>` | `python-sdk-v<version>` | `rust-sdk-v<version>` |
| `<crates>` | `-p wasm -p noise-suppressor --target wasm32-unknown-unknown` | `-p python --target all` | `-p moq-wasm --target all` |
| Notes heading | `## リリースノート` | `## リリースノート（Python）` | `## リリースノート（Rust）` |
| Version file | `package.json` | `pyproject.toml` (not `Cargo.toml`) | `Cargo.toml` |
| Branch | `chore/wasm-release-<version>` | `chore/python-release-<version>` | `chore/rust-release-<version>` |
| Commit | `chore(wasm): release moq-wasm <version>` | `chore(python): release moq-wasm (Python) <version>` | `chore(moq-wasm): release moq-wasm (Rust) <version>` |
| PR title | `chore(wasm): moq-wasm <version> をリリースする` | `chore(python): moq-wasm (Python) <version> をリリースする` | `chore(moq-wasm): moq-wasm (Rust) <version> をリリースする` |
| Workflow | `sdk-release.yml` | `python-release.yml` | `rust-sdk-release.yml` |

## Steps

1. Get the last release: `git fetch origin --tags && git tag --list '<tag prefix>*' --sort=-v:refname | head -1`.
2. List the PRs merged since then that touch the SDK or a crate it builds from (squash-merged subjects end in `(#<number>)`):
   `git log --format='%s' <last tag>..origin/master -- <dir> $(cargo tree --locked <crates> -e normal,build --prefix none --format '{p}' | grep -oE 'crates/[^/)]+' | sort -u)`
3. Read each PR's title and body (prefer the PR read tool; fallback: `gh pr view <number> --json title,body`) and collect the notes heading's section.
4. Show the user the PRs without that section, ask which are user-visible, and write their entries per the `create-pull-request` skill.
5. Pick the version: minor bump (`0.x` → `0.(x+1).0`) if any entry starts with `Breaking:`, else patch bump. Tell the user the version and reason.
6. Create the branch from `origin/master` and:
   - Add `## <version>` under `# Changelog` in `<dir>/CHANGELOG.md` (*Writing the Section*).
   - Set the version in the version file and everywhere in the Install section of `<dir>/README.md` (Python: also the two extras in the prose), then update what depends on it:
     - Browser: the `sdk/js` entry in `package-lock.json`; run prettier on the changed files.
     - Python: `uv lock` in every directory that `git grep -l 'name = "moq-wasm"' -- '*uv.lock'` lists.
     - Rust: `cargo update --workspace --offline`, and the snippet in `docs/architecture/moq-wasm/sdk.md`.
   - Check that the lock file diffs change only `moq-wasm`, and that `node sdk/js/scripts/release-notes.mjs <dir>/CHANGELOG.md <version>` prints the section.
7. Open the release PR via `create-pull-request`. The body lists the included PRs and has no `## リリースノート*` section.
8. After the user merges, confirm with them, check that the version file at `<merge commit>` has `<version>` (the workflow fails otherwise), then tag it: `git tag <tag> <merge commit> && git push origin <tag>`.
9. Wait for the workflow (`gh run list --workflow <workflow>`), then report the GitHub Release URL and its files: the `.tgz` (browser) or the four wheels (Python). If the Rust tests fail against newer unlocked dependencies, report the failing crate and fix it in a new release instead of re-running.

## Writing the Section

Write for an application author deciding what to change, not a PR reviewer. Edit entries rather than pasting them verbatim:
- Order: `Breaking:` first → new APIs/behavior → user-facing bug fixes.
- Group low-impact fixes (protocol limits/malformed messages, GOAWAY migration/edge cases, log/span details) into one closing bullet summarizing coverage with PR numbers.
- Merge entries touching the same API or feature.
- Keep only what the application sees or does; drop cause, background, and old implementation unless needed for migration (keep `Breaking:` migration code).
- Show the section to the user before committing if entries were merged or cut.
