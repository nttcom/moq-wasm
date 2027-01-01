# `moqt` Quint models

Quint models of the state machines listed in [`../state-machines.md`](../state-machines.md). Each file models one machine (or a tightly coupled group) of `crates/moqt`; its header names the code it follows and what one action stands for (one lock hold, or one stretch of a task between two `.await`s).

## Conventions
- The first module of a file is the parameterized model; the modules after it are instances.
- Switches (`const FIX_*`, `const *: bool`) stand for a code change; a model with an unfixed known defect keeps that fix off in `<model>_current` and expects `violation`.
- `<model>_without_<switch>` turns one fix off and must fail; other instances turn off one guard the code relies on and must fail too. They show the invariant is not vacuous and which switch it depends on.
- The header of a model names the code it describes, one `// models: <path>` line per file; a model with a [model-based test](#model-based-tests) names only code the test does not run. CI (`.github/scripts/check-model-sync.py`) warns on a PR that changes a named file outside its unit tests and comments but not the model, so leave out files shared by many machines.
- Instances are small (2 actors, ids 0..3) so that TLC explores **every** reachable state.

## Running
Needs Node and Java 21+ (`quint verify` downloads Apalache, which translates the model for TLC).

```sh
docs/architecture/moqt/models/check.sh                    # every instance with an `// expect:` line, TLC, compared with it
docs/architecture/moqt/models/check.sh migration.qnt      # one file, relative to this directory
docs/architecture/moqt/models/test.sh                     # every module with `run ...Test` definitions
npx @informalsystems/quint@0.34.0 verify --backend tlc --main migration_current --invariant safety migration.qnt
npx @informalsystems/quint@0.34.0 run --main migration_current --invariant safety migration.qnt   # random simulation, prints a trace
```

Each instance module is preceded by `// expect: ok` or `// expect: violation`; `check.sh` compares the TLC outcome of `safety` with it and fails on a mismatch or an error. It also needs python3 and curl, and runs in CI (`model-check`) on the same changes as the model-based tests. `check.sh` starts one Apalache server on a free port for all its instances, so runs in several checkouts don't collide. A bare `quint verify --backend tlc` starts its own server on port 8822 instead: run those one at a time.

To see a counterexample, run `verify` without `--backend tlc` (Apalache, bounded by `--max-steps`) or `run` with the same `--main`; both print the trace.

## Model-based tests
`mbt.sh` generates random traces of each instance preceded by `// mbt: <test> [quint run option ...]` with `quint run --mbt` and replays them on the code with `<test>`, which checks after every step that the code is in the model's state. `<test>` is the full path of an ignored test of the package the model is documented under (`docs/architecture/<package>/models`). The options (such as `--step` for an action that reaches the deep states more often) go to `quint run`. `quint run` stops at the first violation of `safety`, so a marker on an instance that expects one carries `--no-invariant`. The script needs Node and Rust (no Java) and runs in CI on changes to `crates/moqt`, `tests/quint-replay`, `crates/robotics`, the relay, or the models.

```sh
docs/architecture/moqt/models/mbt.sh              # every marked instance of every package, 500 traces each, random seed (printed)
docs/architecture/moqt/models/mbt.sh group_cutover.qnt   # one file, relative to this directory
docs/architecture/moqt/models/mbt.sh ../../relay/models/track.qnt
SEED=1 TRACES=100 docs/architecture/moqt/models/mbt.sh
```

A new test implements `quint_replay::Driver` (dev-only crate `tests/quint-replay`) and calls `quint_replay::replay_all`, which reads the traces, deserializes each state, and replays them. A test keeps a loop of its own when `Driver` does not fit it: it reads the trace's path, ends a trace early, or derives the expected states from the whole trace.

A test drives the code at the granularity of the model's actions (for `new_group_requests.qnt`, `NewGroupRequests` and `ObjectNumbering`, with `now` passed in and the tokio clock paused). If a model action is the part of a task between two `.await`s, the driver must run the task one such part at a time: for `track.qnt`, the relay's sequences stop at each `TrackStep` (`services/relay/src/modules/test_support/track_steps.rs`) until the driver releases them.
