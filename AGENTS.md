# AGENTS.md

## 1. Language
- Reply concisely and politely in the user's language.
- Write documentation and code comments in English unless noted otherwise below.

## 2. Project Scope
This repository implements Media over QUIC Transport (MoQT), a low-latency QUIC-based transport protocol.

### Workspace Layout
- `services/` — standalone deployed processes (servers and bridges: `relay`, `vts`, `ingest-gateway`).
- `crates/` — libraries linked by other crates and SDKs (`moqt`, `broadcast`), including libraries with an optional CLI (`auth-token`).
- `sdk/` — SDKs and plugins released to external users:
  - `sdk/js`: crate `wasm` (Rust in `wasm/`) and npm package `moq-wasm` (TypeScript in `src/`).
  - `sdk/python`: crate `python` and Python package.
  - `sdk/rust`: crate `moq-wasm` (matches the other SDKs' install name for git dependencies).
  - `sdk/gstreamer`: crate `gst-plugin-moqt` (GStreamer `moqtsink` plugin).
- `deploy/` — deployment manifests for `services/` (`deploy/helm/moq-wasm`: Helm chart for the relays, the VTS, and the optional services).
- `moqt` is the central crate; all other crates depend on it, so changes there affect the entire workspace.

### Crate Naming
- Omit any `moqt-` prefix (the workspace is the namespace). Binaries take the package name.
- Pick a name in order:
  1. Implements a spec → spec name (`moqt`, `msf`).
  2. External ecosystem convention → follow it (`gst-plugin-moqt`).
  3. Otherwise → 1–2 kebab-case role words (`relay`, `broadcast`, `ingest-gateway`, `egress-gateway`).
- Abbreviate only if already used in code, flags, or env vars (`msf`, `vts`); otherwise spell out (`auth-token`).

### Draft-Governed Components

| Component | Description | Related Draft |
| --- | --- | --- |
| `moqt` | Core MoQT protocol | `docs/spec/draft-ietf-moq-transport-14.txt`; `docs/spec/draft-ietf-moq-transport-18.txt` (`modules/moqt/version/draft18`) |
| `relay` | MoQT relay server extending `moqt` | `docs/spec/draft-ietf-moq-transport-14.txt`, `docs/spec/draft-ietf-moq-transport-18.txt` (relay sections) |
| `crates/msf` | Object and catalog format over MoQT | `docs/spec/draft-ietf-moq-msf-02.txt`, `docs/spec/draft-ietf-moq-cmsf-01.txt` |
| `crates/mediapack` | Container mux/demux (MPEG-TS, FLV, fMP4, LOC), progressive MP4 index, H.264/AAC helpers; `moqt` feature maps LOC properties to MoQT extension headers | `docs/spec/draft-ietf-moq-loc-04.txt` (`loc` module only) |
| `crates/broadcast` | MSF broadcast writer/reader (`mediapack` ↔ catalog, LOC/CMAF tracks, media timeline, publish policy, track selection) for gateways, `recorder`, `robotics`, and SDKs; extends `msf` and `moqt` with original-publisher logic | `docs/spec/draft-ietf-moq-msf-02.txt` (§5 Catalog, §7 Media timeline, §11 Workflow), `docs/spec/draft-ietf-moq-cmsf-01.txt` (§3.2 switching sets) |
| `crates/secure-objects` | End-to-end object encryption (`protect`/`unprotect`, HKDF key/salt derivation, AEAD limits, Immutable and Encrypted Properties framing over `moqt` objects) | `docs/spec/draft-ietf-moq-secure-objects-01.txt` |
| `crates/robotics` | Robot teleoperation, cloud policies, and data collection (`state`, `control`, `episode`, `action` tracks; `Robot`/`Arbiter` dead-man arbitration; `Driver` writer); extends `broadcast` and `moqt` | `docs/spec/draft-ietf-moq-msf-02.txt` (§8 Event Timeline) |

All other crates under `services/`, `crates/`, `sdk/`, and `examples/` are application/integration components (see each crate's `Cargo.toml` `description` and `docs/architecture/README.md`); draft lookup is normally not required.

### Architecture Documents
- Located at `docs/architecture/<package_name>/` (`<package_name>` = `Cargo.toml` `name`, not the repository path). Main file: `architecture.md` (`sdk.md` for SDKs, `browser-sdk.md` for `wasm`). `docs/architecture/README.md` maps repository paths to package names and docs; add a new doc there.
- External dependency ADRs live in `docs/architecture/decisions/`, one per dependency (`.agents/rules/coding-style.md` "Dependencies").
- Read the architecture doc before structural changes (module layout, layering, task/channel topology).
- Update it in the same change when altering design intent, module boundaries, runtime flow, or key invariants.

## 3. Specifications
- For draft-governed components, treat **only** the listed `Related Draft` as authoritative unless explicitly asked otherwise.
- For other components, skip draft lookup unless spec alignment is explicitly requested.
- Search drafts by section heading or keyword; do not read entire drafts.
- Consult the draft before answering or coding when protocol details are unclear.
- Ask the user how far to implement RFC 2119 requirements (`MUST`, `SHOULD`, `MAY`) before proceeding.
- If still ambiguous after consulting the draft and this file, ask the user rather than guessing.

## 4. Coding Style
Read `.agents/rules/coding-style.md` before your first code edit if not already in context.

@.agents/rules/coding-style.md

## 5. Commands
- Build: `cargo build`
- Test: `cargo test` (run `cargo test -p <package_name>` after changes to verify no regressions)
- Lint (Rust): `cargo clippy --workspace --all-targets --all-features -- -D warnings && cargo fmt --all -- --check`
- Lint (Rust, wasm32): `cargo clippy -p wasm -p moqt -p broadcast -p telemetry -p telemetry-report -p mediapack -p msf -p noise-suppressor -p secure-objects --target wasm32-unknown-unknown -- -D warnings`
- Lint (JavaScript): `npx --prefix examples/browser prettier --check "examples/browser/**/*.{js,jsx,ts,tsx,json,css,md}" "sdk/js/**/*.{js,ts,json,css,md}" "tests/browser-e2e/**/*.{ts,json,md}" --ignore-path .gitignore --ignore-path examples/browser/.prettierignore --ignore-path sdk/js/.prettierignore`
- Lint (GitHub Actions): `actionlint`
- Test (browser unit): `npm test --workspaces --if-present`
- Test (Python): `cd sdk/python && uv run pyright && uv run pytest` (and `uv run pytest` in `examples/python/<project>`)
- Wasm / JS SDK: `npm run wasm -w moq-wasm && npm run build -w moq-wasm`
- Repo rules (§9): `git fetch origin master && .github/scripts/check-repo-rules.py "$(git merge-base origin/master HEAD)"`
- Before push (§9): `cargo metadata --locked --format-version 1 >/dev/null && cargo fmt --all -- --check`
- Quint model sync (§9): `.github/scripts/check-model-sync.py "$(git merge-base origin/master HEAD)"`
- Console web: `npm ci && npm run wasm -w moq-wasm && npm run build -w moq-wasm && npm --prefix services/console/web run format:check && npm --prefix services/console/web run lint && npm --prefix services/console/web run build`
- Relay: `cargo run --bin relay`
- Helm chart: `helm lint --strict deploy/helm/moq-wasm --set image.registry=registry.example/moq-wasm,image.tag=ci && helm lint --strict deploy/helm/moq-wasm --values deploy/helm/moq-wasm/ci/all-values.yaml`, then pipe `helm template` of each into `kubeconform -strict -` as the `helm` job in `.github/workflows/lint.yml` does
- Mutation test (branch diff): `git diff origin/master... > /tmp/pr.diff && cargo mutants --in-diff /tmp/pr.diff -p <package_name>`
- E2E tests: see `tests/README.md` (`./tests/<suite>/run.sh` for relay/service suites, `node tests/browser-e2e/run-*-e2e.mjs` for browser suites)

## 6. Testing Guidelines
Read `.agents/rules/testing.md` before your first code edit if not already in context.

@.agents/rules/testing.md

## 7. Logging
Always use `tracing` (`tracing::info!`, `tracing::debug!`, etc.).

| Level | Role | Examples |
| --- | --- | --- |
| TRACE | Raw network data (disabled in normal operation) | Raw stream bytes, QUIC frame events |
| DEBUG | Detailed state transitions for debugging | Parsed MoQT messages, stream open/close, state transitions |
| INFO | Production milestones | Connection open/close, subscribe/publish start/end, session lifecycle |
| WARN | Recoverable issues | Transient retry, unexpected non-fatal message, early peer stream close |
| ERROR | Fatal failures | Connection failed after retries, malformed/unknown MoQT message, auth/TLS failure |

### OTLP Rules (`INFO` and above)
Logs export over OTLP without inheriting span fields:
- **One event = one `INFO` line**: writing a request (`SUBSCRIBE`, `FETCH`, `PUBLISH`, …) and writing its response (`*_OK`, `*_ERROR`) are separate events. Intermediate steps, cleanup, and `Drop` are `DEBUG`.
- **Fixed message string**: pass every value as a structured field (`tracing::info!(%error, request_id, "SUBSCRIBE_ERROR received")`, never `"... {}"`).
- **Self-contained fields**: include the fields identifying the entity so the log is searchable without its span.

### Spans
- Long-lived spans (track, session) root their own trace and link to the starting request's span (child spans block parent trace export until closed).
- Relay request spans continue the client's trace when the request carries `TRACE_CONTEXT`.

### Field Vocabulary
Use only field names from `.agents/rules/log-fields.md`. Read it before adding or renaming a log or span field, and add new names there before using them.

## 8. Git Conventions
- **Commits**: English, Conventional Commits `type(scope): description`.
  - Types: `feat`, `fix`, `refactor`, `test`, `docs`, `chore`, `ci`.
  - Scope: crate or component name (`moqt`, `relay`, `wasm`, `python`, `moq-wasm`, `broadcast`, `ingest-gateway`, `egress-gateway`, `msf`, `mediapack`, etc.).
  - One logical change per commit (if the message needs "and", split it).
  - Squash-merged commits on `master` are English too, not the Japanese PR title: `gh pr merge <number> --squash --subject "type(scope): description (#<number>)"`.
- **PRs**: Japanese title and body, following `.github/pull_request_template.md` and `.agents/skills/create-pull-request/SKILL.md`.
- **Public repo**: never reference private repos or internal trackers (URLs, repo names, issue/PR numbers) in code, docs, commits, or PRs. Link only from private to public.
- **SDK releases**:
  - Browser (`moq-wasm`): `.agents/skills/release-sdk/SKILL.md`
  - Python (`sdk/python`): `.agents/skills/release-python-sdk/SKILL.md`
  - Rust (`sdk/rust`): `.agents/skills/release-rust-sdk/SKILL.md`

## 9. Enforced Rules
When the user corrects a repeated mistake, fix it, add a row, and enforce it at the highest level that works: architecture, types, a lint or CI check, then prose. Drop a row once its mistake cannot happen.

| Rule | Enforced by |
| --- | --- |
| Python, Rust, and browser E2E tests wait for events or run on a paused clock, not for a fixed time | CI `repo-rules` (`.github/scripts/check-repo-rules.py`), new lines only; in browser E2E only `waitForTimeout` |
| `INFO` and above logs and spans use `.agents/rules/log-fields.md` names and fixed messages | CI `repo-rules`, new lines only |
| A change to the states or transitions of code a Quint model describes updates the model | CI `model-sync` (`.github/scripts/check-model-sync.py`), a warning: compare the two by hand; CI `model-based-tests` for models with a `// mbt:` line; CI `model-check` holds every instance to its `// expect:` line |
| GitHub Actions workflow files parse and pass lint | CI `actionlint` |
| `Cargo.lock` matches `Cargo.toml` and formatting is clean before pushing | CI `repo-rules` (`cargo metadata --locked`) and Claude Code hook `.claude/hooks/check-push.py` |
| Replies to Japanese messages are written in Japanese | Claude Code Stop hook `.claude/hooks/reply-language.py` |
| Child branches are restacked after a parent PR is squash-merged | Script `.github/scripts/restack.sh`; not enforced |
| Never `pkill`/`killall` processes of another worktree | Claude Code hook `.claude/hooks/guard-pkill.py`; other agents and scripts: nothing |
| An unmatched glob reaches the command and unquoted variables split into words as in bash | Claude Code hook `.claude/hooks/shell-options.sh`; other agents: quote the glob |

To break a `repo-rules` rule on purpose, ask the user first, then comment the line: `rule-exception: <reason>; until YYYY-MM-DD; approved by <name>`.
