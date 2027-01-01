# relay-bench

Measures what a draft-18 MoQT relay costs, and compares implementations or two builds of one.
`relay-bench` (Rust) is the load generator: publishers and subscribers in one process over raw
QUIC, so latency is taken on one clock. `bench.py` builds the relays (`building.py`), pins and
samples them (`measuring.py`), and reports (`reporting.py`). Linux only.

The published results are in [Relay performance](../../docs/performance/relay/README.md).

## Scenarios

| Name | Load |
| --- | --- |
| `video-fanout` | 1 publisher, 30 objects/s, 1 group/s, 40,000 bytes for a group's first object and 9,000 for the others, to 200 subscribers |
| `audio-fanout` | 1 publisher, 50 objects/s of 160 bytes, one group each, to 1,000 subscribers |
| `meeting` | 20 participants publishing both tracks above and subscribing to everyone else's (760 subscriptions) |
| `idle` | 2,000 connections subscribed to a track of one 160-byte object/s: memory per connection |
| `connect` | Connect, set up, close, 32 at a time: connections/s and setup time |

Every subscriber has its own connection. Objects published in the measured window (10 s after
a 3 s warmup) count; those still not there 5 s after it are missing.

## What is reported

Latency (publish to receive, so it includes the generator's own stack), delivered, missing,
duplicated and corrupt objects, and errors. Of the relay: CPU time (also per delivered object,
or per connection for `connect`), RSS, RssAnon, peak RSS, threads, context switches and UDP
receive drops over the window, and the size of its binary (as built, stripped, gzipped). CPU
time excludes interrupt time where the kernel accounts it apart.

The relay is the session its start command opens: a wrapper script or several processes are
summed, so memory that processes share counts once in each, and peak RSS is the sum of each
process's peak. The start command must stay in the foreground, and what it starts must not open
a session of its own.

`--capacity video-fanout` (or `audio-fanout`) finds the most subscribers that get everything
with p99 latency under 50 ms. A generator whose publish lag reaches 5 ms (p99), or that uses 85%
of its CPUs, yields no capacity.

## Run

```shell
python3 tests/relay-bench/bench.py build moq-wasm moq-dev
python3 tests/relay-bench/bench.py run --impl moq-wasm --impl moq-dev \
  --scenario video-fanout --scenario audio-fanout --runs 5 --out results.json
python3 tests/relay-bench/bench.py report results.json
python3 tests/relay-bench/bench.py changes results.json
```

The relay gets 2 physical cores for a scenario and 1 for a capacity search (`--relay-cpus` sets
both), the generator the rest (`--generator-cpus`). A run waits until other processes use under
5% of the machine and of the relay's CPUs. `results.json` keeps every attempt and the CPUs of
each; `results.json.logs/` has the relay and generator logs. A `connect` run writes up to
300 MB of relay log.
`--generator-argument=--subscribers=100` passes a flag to the generator (`relay-bench --help`).

Each run, or capacity search, counts as one of:

| Class | Meaning |
| --- | --- |
| valid | Measured |
| noisy | Other processes used more than that, also after 3 repeats. In the medians, marked `†` |
| failed | An error, the relay exited, or the generator or an error stopped a capacity search. Named, not in the medians |
| absent | The session ended before it. Named |

`changes` is the short view for a change log. It takes the implementations in `--impl` order and
shows each one's change from the one before it: binary size, relay CPU per delivered object (per
connection for `connect`), RSS, memory per connection, latency, UDP receive drops and
connections per second. `(~)` marks a change within noise. Capacity results are left out.

## Compare builds

`label=name@path` runs the binary at `path` with the settings of `name`:
`--impl before=moq-wasm@/path/to/old/relay --impl after=moq-wasm`. `build` writes
`<binary>.build.json` (revision, build command, compiler, sha256) next to the binary. Results say
how a binary was built only from such a file with a matching sha256, so copy it with the binary:

```shell
python3 tests/relay-bench/bench.py build moq-wasm   # at the old revision; `binary` in its TOML file is the path
cp target/dist/relay /path/to/old/relay
cp target/dist/relay.build.json /path/to/old/relay.build.json
```

A build sees only `PATH`, `HOME`, `CARGO_HOME`, `RUSTUP_HOME`, `TMPDIR` and the proxy variables
of the caller's environment. Cargo's configuration files (`$CARGO_HOME/config.toml`) still apply.

A session runs copies of the generator and the relays from a temporary directory, so a rebuild
or a build cache cleaner does not change it halfway. A wrapper script given as a relay must
therefore name what it starts by absolute path; no sizes are recorded for it. Results are meant
to be published: they name a binary relative to the repository, or by its file name alone.

The generator also runs alone, against any draft-18 relay (raise `ulimit -n` for many
subscribers):

```shell
cargo run --release -p relay-bench -- --url moqt://127.0.0.1:4443 --scenario video-fanout
```

## Add an implementation

Add `implementations/<name>.toml`: display name, repository, pinned revision, licence, build
command, binary path, start command and environment (`{binary}`, `{port}`, `{tmp}` are filled
in), port, and notes on its runtime configuration. It must speak `moqt-18` over raw QUIC and
admit anonymous clients. Build and run it the way its project ships it.
