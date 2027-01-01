# Coding Style Rules

Shared by all agents.

## Implementation Principles
- **YAGNI**: implement only what the current requirement needs. Add options, abstractions, generics, or extension points only on a second concrete use case.
- **Minimal diff**: prefer the smallest change that meets the requirement unless refactoring is explicitly requested.
- **Out-of-scope issues**: record unrelated bugs or design issues via the `todo-add` skill; do not fix them inline or only mention them.
- **Root cause first**: reproduce a bug and explain its mechanism before fixing it. Retries, sleeps, wider timeouts, defensive checks, or call-site special cases without a stated mechanism are symptom patches, not fixes.
- **Refactor in-task** (rather than leaving a TODO) when:
  - 3+ identical values are passed into multiple functions or the same tuple crosses modules → introduce a struct.
  - A fix repeats in N places → consolidate first, then fix; extend existing primitives or generalize helpers instead of copying.
  - Fixing an awkward internal shape beats patching around it (applies to internal and public APIs).
- **Stacked PRs**: when a fix needs a refactor, open the refactor PR first and stack the fix PR on top—never mix both in one PR.

## Lower Layers
Lower layers are shared crates: `moqt`, `broadcast`, `msf`, `mediapack`, `sdk/js`, `sdk/python`, `sdk/rust`.
- Fix lower-layer bugs in the lower layer, not with caller workarounds.
- When a clean caller design needs a missing lower-layer capability, propose adding it (state signature, default behavior, and caller benefit) and wait for approval rather than bending the caller around the gap. What the task needs satisfies YAGNI; extra options still wait for a second use case.
- Open the lower-layer PR first and stack the caller PR on top.

## Comments
- Add doc comments to crate-exported items when the signature does not show failure conditions, required call order, or the implemented draft section.
- Comment invariants behind `panic!`/`unreachable!` and abbreviation meanings in type declarations.
- Keep change history, past implementations, migration notes, review discussion, TODO speculation, and future plans out of code (put them in commits or PRs; a reason that still holds goes in the architecture doc).

## Naming
- Abbreviations are allowed.
- Channels: `*_sender` and `*_receiver`.
- MoQT terms: use draft terminology. A track started via `PUBLISH` is a subscription (draft-14 §5.1) and a publisher serves a track, so never name MoQT state `Publication`. Application-facing APIs may use `Publication`.

## Error Handling
- Default to `anyhow::Result`.
- Use a `thiserror` enum when callers branch on failure kinds (instead of `downcast_ref` or string matching); mark crate-exported enums `#[non_exhaustive]`.
- Return `Result` for recoverable failures—no `panic!`/`unwrap`.
- Allow `panic!`/`unwrap` only at startup when continuing is unsafe; allow `panic!`/`unreachable!` only for proven unreachable states.
- Return type priority: `Result` (caller needs failure reason/recovery) → `Option` (absence is normal) → `bool` (pure yes/no; use an enum if states may grow).

## HTTP APIs
Applies to the JSON APIs of `services/`:
- An error body is `{"error": "<code>"}` with a fixed snake_case code. Reuse the code another service already sends for the same failure. Details go to the log, never to the body.
- Invalid input answers 4xx; a failing dependency (VTS, store, database) answers 502 or 503, never 400.
- Callers branch on the code, not on the status alone.
- New fields are snake_case, unless a specification names them or the object already uses camelCase. Do not rename released fields only for this rule.
- A new time field carries its unit: `*_ms` (Unix time or duration in milliseconds) or `*_seconds`.

## Async / Tasks
- Encapsulate background tasks in a struct owning `JoinHandle`; spawn via `run() -> Self`.
- For command-driven tasks, store `mpsc::Sender` alongside `JoinHandle` (actor pattern).
- Place task files in the directory matching their responsibility, not necessarily their spawn site (e.g. `crates/moqt/src/modules/moqt/runtime/tasks/uni_stream_receive_task.rs`).
- After an `await` in TypeScript, the call, session, or page may have been closed, restarted, or switched. Before writing state or sending, check that what you started with is still the current one, on every pass of a loop; update React state from its previous value (`setX((x) => ...)`).

## Async Primitives
- Prefer `tokio` over `std` for async synchronization, file I/O, and time.
- `std::sync::Mutex` is acceptable only when never held across `.await`.

## Imports
- Use `use` declarations; avoid inline full paths unless needed for disambiguation.
- When `std` and `tokio` share a type name in one file, qualify with the module path (e.g. `std::sync::Mutex`) instead of aliasing.

## Module Structure
- Split modules and structs by SOLID principles and functional cohesion.
- Use `foo.rs` + `foo/` instead of `foo/mod.rs`.

## Dependencies
- Minimize external crates; prefer existing dependencies.
- Adding an external crate or tool needs an ADR only when the choice has a reason that is not obvious: a technical, legal, licence, size, or measured reason against an alternative, a version pin or feature flag that must stay, a limit accepted on purpose, or an external contract. Otherwise give the reason in the PR body. The ADR is `docs/architecture/decisions/<dependency>.md` (e.g. `docs/architecture/decisions/gstreamer.md`), listed in `docs/architecture/README.md`, with the sections **What**, **Context** (the requirement), **Alternatives** (and trade-offs), and **Decision** (and rationale).
- Add a package to an existing ADR's `Usage` section, in one line, only when its use brings a new capability, feature flag, or constraint.
- A crate family shares the ADR of its main crate (`gstreamer-app` is in `gstreamer.md`).

## Unsafe
- Prohibited unless required by the compiler or FFI.
