# Relay performance

This report measures what this repository's MoQT relay (moq-wasm) costs, and compares it with other MoQT relays under the same load. This first edition, of 2027-01-01, compares it with [moq-dev's `moq-relay`](https://github.com/moq-dev/moq). [changes.md](changes.md) lists which change to moq-wasm moved which number.

In the four media scenarios, moq-wasm used less CPU and memory than moq-dev and had lower latency. One of these gaps, CPU in `meeting`, is within noise. With 1 core, it served 42% more video subscribers and 36% more audio subscribers than moq-dev. moq-dev accepts 1.7 times as many connections per second, and it still delivers every object when the machine is overloaded, while moq-wasm loses many.

Each relay ran alone with the load generator on one machine. The report says nothing about packet loss or wide-area networks.

## What was compared

| | moq-wasm | moq-dev |
|---|---|---|
| Revision | `a9ce2560859f` | `3d930e3e8405` |
| Licence | MIT | MIT OR Apache-2.0 |
| Build | `dist` profile: fat link-time optimisation (LTO), one codegen unit | Its release profile with the `jemalloc` feature, as its packages ship it: fat LTO, one codegen unit, stripped |
| Allocator | jemalloc | jemalloc |
| Compiler | rustc 1.100.0 | rustc 1.100.0 |
| Protocol | MoQT draft-18 over raw QUIC | MoQT draft-18 over raw QUIC |
| Settings | Authentication off, log level info | Authentication off, log level info |

The moq-wasm revision is the measured one. Later commits on `master` may perform differently. The start commands and settings are in [`implementations/`](../../../tests/relay-bench/implementations).

## Results

Each cell is the median of 5 runs, with the lowest and highest run in parentheses. Lower is better, except for connections per second and the number of subscribers. `(~)` means that the ranges of the two relays overlap, so the difference is within noise.

| Metric | Scenario | moq-wasm | moq-dev | moq-wasm against moq-dev |
|---|---|---:|---:|---:|
| Relay CPU per delivered object (µs) | video-fanout | 19.33 (18.83–19.50) | 24.83 (24.67–25.50) | -22.1% |
|  | audio-fanout | 39.94 (39.72–40.08) | 56.60 (56.40–58.58) | -29.4% |
|  | meeting | 24.87 (24.47–25.33) | 30.27 (24.21–30.95) | -17.8% (~) |
|  | idle | 54.50 (52.50–55.00) | 70.00 (70.00–70.50) | -22.1% |
| Latency p50 (ms) | video-fanout | 0.48 (0.46–0.48) | 0.64 (0.62–0.66) | -25.4% |
|  | audio-fanout | 6.01 (5.95–6.05) | 8.19 (8.06–8.45) | -26.6% |
|  | meeting | 0.16 (0.16–0.17) | 0.24 (0.23–0.29) | -30.9% |
|  | idle | 12.86 (12.61–13.31) | 17.54 (17.41–17.66) | -26.6% |
| Latency p99 (ms) | video-fanout | 2.98 (2.93–3.06) | 4.29 (4.13–5.05) | -30.6% |
|  | audio-fanout | 9.28 (9.15–9.34) | 14.53 (14.34–15.62) | -36.1% |
|  | meeting | 0.47 (0.44–0.49) | 0.64 (0.61–0.90) | -25.5% |
|  | idle | 22.14 (21.89–23.42) | 28.80 (28.29–29.70) | -23.1% |
| RSS (MiB) | video-fanout | 59.4 (59.3–59.7) | 74.0 (73.7–74.7) | -19.8% |
|  | audio-fanout | 218.9 (217.2–219.3) | 240.9 (240.8–241.3) | -9.1% |
|  | meeting | 185.8 (185.3–185.9) | 222.4 (222.1–222.9) | -16.5% |
|  | idle | 294.2 (291.7–296.0) | 332.8 (332.1–333.1) | -11.6% |
|  | connect | 78.1 (77.5–80.1) | 66.2 (63.5–66.6) | +17.8% |
| Memory per connection (KiB) | idle | 144.2 (143.0–145.2) | 159.3 (159.0–159.5) | -9.5% |
| Connections per second | connect | 6,309 (6,271–6,333) | 10,797 (10,751–10,829) | -41.6% |
| Relay CPU per connection (ms) | connect | 0.318 (0.316–0.322) | 0.356 (0.354–0.356) | -10.6% |
| Most subscribers on 1 core | video-fanout | 1,350 (1,300–1,350) | 950 (950–1,000) | +42.1% |
|  | audio-fanout | 1,062 (1,031–1,062) | 781 (781–812) | +36.0% |
| Stripped binary (bytes) |  | 17,872,608 | 38,167,192 | -53.2% |

`video-fanout` is 1 publisher to 200 subscribers, `audio-fanout` is 1 publisher to 1,000 subscribers, `meeting` is 20 participants who all receive each other, and `idle` is 2,000 connections that receive one small object per second. The [relay-bench README](../../../tests/relay-bench/README.md#scenarios) has the exact loads.

In every counted run of a scenario, and in every passing probe of a search, both relays delivered every object once and intact, with no connection, subscription, or stream error, and the kernel dropped no datagram at either relay's socket.

### Where moq-wasm is worse

- **Connections per second.** moq-dev accepts 1.7 times as many (10,797 against 6,309), and its median setup took 2.77 ms against 5.09 ms. It runs one QUIC worker per CPU and used 3.8 of the 4 logical CPUs, while moq-wasm used only 2.0. moq-wasm serves its clients from one QUIC endpoint, which processes the first TLS flight of each connection under one lock. We infer this cause from the code and a CPU profile. No experiment has proven it.
- **Overload.** We ran `audio-fanout` with 24 busy loops on the 16 CPUs. moq-wasm missed 25% to 46% of the objects at `a9ce2560859f`, and 5% to 43% with the [change made after it](changes.md#7-two-held-streams-checked-per-close-held). moq-dev missed none and had a lower p99 latency, 3.4 s against 9.6 s and 6.9 s. Each figure covers 8 attempts. We do not know the cause of the rest of the gap.
- **Memory in `connect`.** RSS was 78.1 MiB against 66.2 MiB. The same moq-wasm build without jemalloc had 58.9 MiB ([changes.md](changes.md)).
- **Connection setup in `video-fanout`.** The median setup took 6.21 ms (6.05–6.82), against 4.48 ms (4.25–4.86) for moq-dev. In the other three scenarios moq-wasm was faster.
- **Cost for the clients.** The load generator used 1.77 cores (1.75–1.80) to receive `audio-fanout` from moq-wasm and 1.56 (1.55–1.61) from moq-dev. In `meeting` it used 0.71 (0.69–0.73) and 0.60 (0.59–0.60). We have not looked for the cause.
- **Context switches in `idle`.** moq-wasm made 1,170 per second (1,156–1,197), moq-dev 427 (417–479).

## How to read the numbers

- **CPU per delivered object** is all CPU time of the relay in the measured window, divided by the objects that subscribers received. It includes receiving, encryption, and acknowledgements. Compare it within a scenario, not between scenarios. CPU time is recorded in steps of 10 ms, which is about 1% of a `video-fanout` or `idle` run.
- **`meeting` CPU** is within noise because of one moq-dev run. That run used 24.21 µs per object and had the highest p50 latency of the five. The other four used 29.61 to 30.95 µs.
- **Latency** is the time between publishing and receiving an object, so it includes the generator's own QUIC stack. In `audio-fanout` the relay's CPU may be what limits it, which we have not verified. One object for 1,000 subscribers costs moq-wasm about 40 ms of CPU time, which is 10 ms on 4 logical CPUs, and the p99 is 9.28 ms. For moq-dev the same sum gives 14 ms, and the p99 is 14.53 ms.
- **`video-fanout` latency** cannot have that limit, because the relay uses only 0.12 of its 4 logical CPUs there. One object in 30 has 40,000 bytes, so the p99 may show how long that object takes to reach all 200 subscribers. We have not verified this either.
- **RSS** is the relay's resident memory at the end of the window. **Memory per connection** is the RSS of `idle` minus the RSS before the first client, divided by 2,000.
- **Binary size** is not a like-for-like measure. Each relay has features that the other lacks. moq-dev ships stripped, so the table compares stripped files. The unstripped moq-wasm binary has 21,761,496 bytes.
- **Most subscribers on 1 core** is the largest number of subscribers in a search that got every object with a p99 latency under 50 ms, when the relay had 1 physical core. The search stops within 5% of the limit, and near it the same number can pass once and fail once. Probes above the limit did miss objects, on both relays. The other rows use a fixed load and do not show a maximum.

## Method

- **Host.** AMD EPYC 9B45 virtual machine with 16 vCPUs, Linux 7.0.0. `net.core.rmem_max` and `net.core.wmem_max` were 4 MiB. moq-dev's production guide raises both to 8 MiB, and moq-wasm asks for an 8 MiB receive buffer, so neither relay had its recommended host settings.
- **Pinning.** The relay had 2 physical cores (4 logical CPUs). The generator had the other 12 logical CPUs and used at most 16% of them in the four media scenarios.
- **Order.** Each run started a fresh relay. The builds took turns within each round, so a drift of the machine affected all of them.
- **Window.** Each run measured 10 s after a warmup of 3 s. An object that had not arrived 5 s after the window counted as missing.
- **Noise.** A run was repeated, up to 3 times, when other processes used more than 5% of the machine or of the relay's CPUs. The media scenarios of this session took 182 attempts for 160 counted runs. One counted run is still noisy. It belongs to an intermediate build and is marked `†` in [changes.md](changes.md).
- **Discarded losses.** Two discarded attempts of an intermediate moq-wasm build missed 1,526 and 8,181 of 500,000 objects in `audio-fanout`. Other processes used 54% and 62% of the machine at the time. This is not specific to that build: see the overload test above.

The [relay-bench README](../../../tests/relay-bench/README.md) describes the scenarios, the metrics, and the rules in full.

## Limits

- Everything ran over loopback on one host. The generator and the relay share caches and memory bandwidth, and no packet is lost, delayed, or reordered by a network.
- The generator is this project's own client. It sends the same load to both relays, but another client may batch or acknowledge differently.
- WebTransport, TLS client authentication, token checks, and links between relays were not measured.
- Each scenario has one load. Other object sizes or subscriber counts may rank the relays differently.

## Data

| File | Content |
|---|---|
| [2027-01-01-steps.json](results/2027-01-01-steps.json) | Every step of [changes.md](changes.md) and moq-dev in the four media scenarios. Its `connect` runs are an interrupted attempt. Ignore them. |
| [2027-01-01-connect.json](results/2027-01-01-connect.json) | The `connect` scenario |
| [2027-01-01-capacity.json](results/2027-01-01-capacity.json) | The search for the most subscribers |
| [2027-01-02-held.json](results/2027-01-02-held.json) | The latest step of [changes.md](changes.md) against the one before it |
| [2027-01-02-overload.json](results/2027-01-02-overload.json) | `audio-fanout` with busy loops on every CPU. The harness marks every run as noisy, as intended. |

Each file records the host, compiler, revisions, build commands, binary hashes, and every attempt. `python3 tests/relay-bench/bench.py report <file>` prints all metrics.

## Reproduce

You need Linux, Python 3.11 or newer, a Rust toolchain, and a machine with nothing else running. Check out the moq-wasm revision above (`git fetch origin pull/3450/head` if `master` lacks it), then run:

```shell
python3 tests/relay-bench/bench.py build moq-wasm moq-dev
python3 tests/relay-bench/bench.py run --impl moq-wasm --impl moq-dev --runs 5 \
  --scenario video-fanout --scenario audio-fanout --scenario meeting --scenario idle --scenario connect \
  --out results.json
python3 tests/relay-bench/bench.py run --impl moq-wasm --impl moq-dev --runs 5 \
  --capacity video-fanout --capacity audio-fanout --out capacity.json
python3 tests/relay-bench/bench.py report results.json capacity.json
```

To measure an intermediate step, build its revision from [changes.md](changes.md) and pass the binary as [Compare builds](../../../tests/relay-bench/README.md#compare-builds) describes.

## Add a relay or an edition

To add a relay, write its TOML file as [Add an implementation](../../../tests/relay-bench/README.md#add-an-implementation) describes. Then measure a new edition that includes it.

To add an edition:

1. Measure every relay and build that you compare in one session. Numbers from different sessions are not comparable.
2. Add the results as `results/<date>-<content>.json`. Keep the files of earlier editions.
3. Replace the revisions, results, and limits in this file with those of the new edition.
4. Add an entry to [changes.md](changes.md) for each change since the last edition. Do not edit the old entries.
