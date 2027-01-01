# Relay performance change log

This log lists the changes to moq-wasm's relay that were made for performance, and which metric each one moved. [README.md](README.md) has the comparison with other relays, the method, and the limits.

Each step contains all steps above it. Its numbers compare it with the step before it, as medians of 5 runs. "Within noise" means that the lowest-to-highest ranges of the two steps overlap. A hash names the commit that was measured. The measured commits are in [pull request #3450](https://github.com/nttcom/moq-wasm/pull/3450/commits), because merging can change a hash on `master`.

## 2027-01-01

| Label | Step |
|---|---|
| `base` | `master` before this work, with only the benchmark added (`beac65c90b`) |
| `notrace` | Tokio's tracing instrumentation removed |
| `udp` | 8 MiB UDP receive buffer |
| `streams` | Few remote streams announced |
| `shared` | Payloads shared with quinn |
| `dist` | Build profile with fat LTO |
| `jemalloc` | jemalloc as the allocator |
| `held` | Two held streams checked per close. Measured later, in its own session |

All steps up to `jemalloc` together:

| Metric | Scenario | Before (`base`) | After (`jemalloc`) | Change |
|---|---|---:|---:|---:|
| Relay CPU per delivered object (µs) | video-fanout | 22.33 (21.67–22.67) | 19.33 (18.83–19.50) | -13.4% |
|  | audio-fanout | 54.30 (54.24–54.50) | 39.94 (39.72–40.08) | -26.4% |
|  | meeting | 32.93 (32.60–33.98) | 24.87 (24.47–25.33) | -24.5% |
|  | idle | 72.00 (70.50–73.50) | 54.50 (52.50–55.00) | -24.3% |
| Latency p50 (ms) | video-fanout | 0.52 (0.50–0.52) | 0.48 (0.46–0.48) | -7.4% |
|  | audio-fanout | 8.19 (8.10–8.26) | 6.01 (5.95–6.05) | -26.6% |
|  | meeting | 0.21 (0.21–0.22) | 0.16 (0.16–0.17) | -22.7% |
|  | idle | 18.18 (17.54–18.43) | 12.86 (12.61–13.31) | -29.2% |
| Latency p99 (ms) | video-fanout | 3.89 (3.73–4.01) | 2.98 (2.93–3.06) | -23.5% |
|  | audio-fanout | 13.50 (13.31–13.89) | 9.28 (9.15–9.34) | -31.3% |
|  | meeting | 0.65 (0.64–0.83) | 0.47 (0.44–0.49) | -26.9% |
|  | idle | 28.54 (27.39–29.44) | 22.14 (21.89–23.42) | -22.4% |
| RSS (MiB) | video-fanout | 88.3 (87.6–89.1) | 59.4 (59.3–59.7) | -32.8% |
|  | audio-fanout | 354.4 (347.0–356.8) | 218.9 (217.2–219.3) | -38.2% |
|  | meeting | 206.4 (206.0–207.9) | 185.8 (185.3–185.9) | -10.0% |
|  | idle | 543.8 (542.3–544.8) | 294.2 (291.7–296.0) | -45.9% |
|  | connect | 113.5 (109.2–115.0) | 78.1 (77.5–80.1) | -31.2% |
| Memory per connection (KiB) | idle | 271.2 (270.4–271.7) | 144.2 (143.0–145.2) | -46.8% |
| Connections per second | connect | 4,725 (4,699–4,745) | 6,309 (6,271–6,333) | +33.5% |
| Relay CPU per connection (ms) | connect | 0.434 (0.430–0.437) | 0.318 (0.316–0.322) | -26.7% |
| Most subscribers on 1 core | video-fanout | 1,000 (975–1,050) | 1,350 (1,300–1,350) | +35.0% |
|  | audio-fanout | 812 (812–843) | 1,062 (1,031–1,062) | +30.8% |
| Stripped binary (bytes) |  | 23,168,696 | 17,872,608 | -22.9% |

### 1. Tokio's tracing instrumentation removed (`notrace`)

`refactor(moqt)!: drop tokio tracing instrumentation and task names` (`d0a7659cce`)

With Tokio's `tracing` feature on, Tokio created a span for every task, lock, channel, and timer, and entered it on every poll. Nothing read these spans any more.

- CPU per object: `meeting` -8.2%, `idle` -6.9%, `audio-fanout` -6.5%. `video-fanout` is within noise.
- p99 latency: `idle` -9.4%, `meeting` -9.3%, `audio-fanout` -6.2%.
- RSS: -2.8% to -5.3% in the four media scenarios.
- `connect`: connections per second +1.7%, CPU per connection -4.2%.

### 2. 8 MiB UDP receive buffer (`udp`)

`fix(moqt): ask for an 8 MiB UDP receive buffer on every QUIC endpoint` (`73750a3e3e`)

The sockets kept the default buffer of the operating system, and the kernel dropped datagrams when many arrived at once. The host allows 4 MiB, so the relay got 4 MiB here.

- Datagrams dropped in the measured window: 214,917 to 0 in `audio-fanout`, 7,369 to 0 in `idle`, 2,393 to 0 in `video-fanout`. No object was missing before this step either, because QUIC retransmits lost data.
- p99 of the connection setup: 83.45 to 14.40 ms in `idle`, 79.36 to 15.36 ms in `audio-fanout`.
- CPU per object: `idle` -6.7%. The other three are within noise.
- RSS: `audio-fanout` -5.3%.
- Cost: the median connection setup rose, 6.43 to 7.74 ms in `idle` and 6.85 to 7.84 ms in `audio-fanout`. Datagrams may now wait in the buffer where they were dropped before. We did not verify this.
- `connect`: connections per second -1.4%, and the median setup rose from 4.61 to 6.75 ms, most likely because the 528 datagrams that were dropped before now wait in the buffer. CPU per connection +1.5%.

### 3. Few remote streams announced (`streams`)

`refactor(moqt): announce few remote streams until a client uses them` (`df49515e63`)

quinn, the QUIC library, allocates state for every stream that a peer may open. The relay now announces at most 128 streams of each direction, and raises a direction to its configured limit once the client has opened 64.

- Memory per idle connection: 261.9 to 137.0 KiB (-47.7%).
- RSS: `idle` -46.4%, `audio-fanout` -37.9%, `video-fanout` -27.4%, `meeting` -1.8%.
- CPU per object and latency: within noise.
- Cost: a client that opens more than 128 streams at once waits one round trip, and two rarer cases stall or are refused. The [moqt architecture doc](../../architecture/moqt/architecture.md) describes them.
- `connect`: connections per second +17.3%, CPU per connection -9.2%, RSS -51.5%.

### 4. Payloads shared with quinn (`shared`)

`refactor(moqt): share object payloads with quinn instead of copying them` (`788a1f0fdb`)

The relay copied each payload twice for every subscriber. Subscribers now share one allocation. Payloads under 1 KiB are still copied, so audio does not change.

- RSS: `video-fanout` -12.2%, `meeting` -5.9%.
- p99 latency: `video-fanout` -10.5%, `meeting` -8.0%.
- CPU per object: `video-fanout` -3.1%, `meeting` -1.4%.
- `audio-fanout` and `idle`: within noise.
- Cost: `connect` used 1.9% more CPU per connection. We have not looked for the cause.

### 5. Build profile with fat LTO (`dist`)

`chore(relay): build the relay's images with a fat-LTO dist profile` (`7cc47f6ac5`)

The published images now use a profile with fat LTO and one codegen unit. Other builds keep the release profile, because this one takes several times longer.

- Binary: 32,093,992 to 21,097,264 bytes (-34.3%), stripped -24.9%.
- CPU per object: `meeting` -9.9%, `audio-fanout` -8.3%, `video-fanout` -7.3%, `idle` -6.5%.
- p99 latency: `idle` -8.1%, `video-fanout` -5.9%. The other two are within noise.
- `connect`: CPU per connection -10.8%. Connections per second are within noise.

### 6. jemalloc as the allocator (`jemalloc`)

`refactor(relay): allocate with jemalloc` (`a9ce256085`)

The relay allocates and frees memory for every object that it forwards. The [decision record](../../architecture/decisions/tikv-jemallocator.md) has the reasons and consequences.

- CPU per object: `audio-fanout` -9.4%, `meeting` -7.5%, `idle` -5.2%. `video-fanout` is within noise.
- p99 latency: `audio-fanout` -8.2%, `meeting` -6.0%. The other two are within noise.
- Cost: RSS rose by 14.3% in `video-fanout`, 9.4% in `audio-fanout`, 5.7% in `idle`, and 3.6% in `meeting`. The binary grew by 3.1%.
- `connect`: connections per second +6.8%, CPU per connection -8.7%, RSS +32.5%.

### 7. Two held streams checked per close (`held`)

`refactor(moqt): check two held streams per close instead of all of them` (`98ebf21cea`)

The relay holds each closed stream until its data is acknowledged. At each close it checked every held stream, so a close cost more the more streams were in flight. It now checks two. We had dropped this change because it moved nothing at normal load, and took it back when the overload test showed a gain.

- Normal load: all metrics of `video-fanout`, `audio-fanout`, `meeting`, and `idle` are within noise ([2027-01-02-held.json](results/2027-01-02-held.json)). `connect` used 0.2% less CPU per connection.
- Overload, `audio-fanout` with 24 busy loops on the 16 CPUs ([2027-01-02-overload.json](results/2027-01-02-overload.json)). The ranges of `jemalloc` and `held` overlap, so read the gain as a tendency:

| | base | jemalloc | held | moq-dev |
|---|---:|---:|---:|---:|
| Objects missing of 500,000, median of 8 attempts | 250,563 (211,880–335,519) | 182,930 (124,912–228,337) | 96,816 (25,970–217,003) | 0 |
| Relay CPU per delivered object (µs), median of 2 runs | 37.35 | 52.22 | 35.04 | 25.27 |
| p99 latency (ms), median of 2 runs | 10,912 | 9,601 | 6,865 | 3,351 |

The measured build was `a9ce256085` with only this change added. A later fix, `fix(moqt): reset a finished stream its peer stopped`, belongs to this change and was not measured: it stops the relay from resending data that a subscriber has refused.

### Step tables

`python3 tests/relay-bench/bench.py changes` printed these tables from [2027-01-01-steps.json](results/2027-01-01-steps.json). The interrupted `connect` runs of that file are left out. The `connect` rows come from [2027-01-01-connect.json](results/2027-01-01-connect.json). Each cell has the median and its change from the column to its left. `(~)` marks a change within noise. `†` marks a median that includes a noisy run: run 2 of `udp` in `meeting`.

The last column is moq-dev, so its change is from the latest moq-wasm.

| metric | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| binary (bytes) | 32,374,232 | 31,979,112 -1.2% | 31,981,200 +0.0% | 31,990,696 +0.0% | 32,093,992 +0.3% | 21,097,264 -34.3% | 21,761,496 +3.1% | 38,167,200 +75.4% |
| stripped (bytes) | 23,168,696 | 23,002,704 -0.7% | 23,006,360 +0.0% | 23,009,760 +0.0% | 23,072,136 +0.3% | 17,320,760 -24.9% | 17,872,608 +3.2% | 38,167,192 +113.6% |
| stripped, gzip -9 (bytes) | 9,007,933 | 9,005,809 -0.0% | 9,011,788 +0.1% | 9,005,993 -0.1% | 9,026,270 +0.2% | 7,372,237 -18.3% | 7,557,066 +2.5% | 17,035,243 +125.4% |

#### Relay CPU per delivered object (µs); `connect`: relay CPU per connection (ms)

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| video-fanout | 22.33 | 21.50 -3.7% (~) | 21.67 +0.8% (~) | 21.33 -1.5% (~) | 20.67 -3.1% | 19.17 -7.3% | 19.33 +0.9% (~) | 24.83 +28.4% |
| audio-fanout | 54.30 | 50.76 -6.5% | 47.52 -6.4% (~) | 47.50 -0.0% (~) | 48.04 +1.1% (~) | 44.06 -8.3% | 39.94 -9.4% | 56.60 +41.7% |
| meeting | 32.93 | 30.23 -8.2% | 30.49 +0.9% (~) † | 30.26 -0.8% (~) | 29.84 -1.4% | 26.88 -9.9% | 24.87 -7.5% | 30.27 +21.7% (~) |
| idle | 72.00 | 67.00 -6.9% | 62.50 -6.7% | 62.00 -0.8% (~) | 61.50 -0.8% (~) | 57.50 -6.5% | 54.50 -5.2% | 70.00 +28.4% |
| connect | 0.434 | 0.415 -4.2% | 0.422 +1.5% | 0.383 -9.2% | 0.390 +1.9% | 0.348 -10.8% | 0.318 -8.7% | 0.356 +11.9% |

#### RSS (MiB)

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| video-fanout | 88.3 | 85.1 -3.7% | 85.4 +0.3% (~) | 61.9 -27.4% | 54.4 -12.2% | 51.9 -4.5% | 59.4 +14.3% | 74.0 +24.7% |
| audio-fanout | 354.4 | 344.0 -2.9% | 325.8 -5.3% | 202.3 -37.9% | 205.3 +1.4% (~) | 200.1 -2.5% (~) | 218.9 +9.4% | 240.9 +10.1% |
| meeting | 206.4 | 195.4 -5.3% | 196.6 +0.6% (~) † | 193.1 -1.8% | 181.7 -5.9% | 179.3 -1.3% | 185.8 +3.6% | 222.4 +19.7% |
| idle | 543.8 | 528.6 -2.8% | 525.6 -0.6% | 281.6 -46.4% | 281.0 -0.2% (~) | 278.4 -0.9% | 294.2 +5.7% | 332.8 +13.1% |
| connect | 113.5 | 115.1 +1.4% (~) | 121.8 +5.8% (~) | 59.1 -51.5% | 59.2 +0.3% (~) | 58.9 -0.5% (~) | 78.1 +32.5% | 66.2 -15.1% |

#### Memory per connection (KiB)

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| idle | 271.2 | 263.8 -2.7% | 261.9 -0.7% | 137.0 -47.7% | 136.9 -0.0% (~) | 136.7 -0.2% (~) | 144.2 +5.5% | 159.3 +10.5% |

#### Relay UDP receive drops

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| video-fanout | 2,392 | 2,393 +0.0% (~) | 0 -100.0% | 0 (~) | 0 (~) | 0 (~) | 0 (~) | 0 (~) |
| audio-fanout | 228,462 | 214,917 -5.9% (~) | 0 -100.0% | 0 (~) | 0 (~) | 0 (~) | 0 (~) | 0 (~) |
| meeting | 0 | 0 (~) | 0 (~) † | 0 (~) | 0 (~) | 0 (~) | 0 (~) | 0 (~) |
| idle | 7,088 | 7,369 +4.0% (~) | 0 -100.0% | 0 (~) | 0 (~) | 0 (~) | 0 (~) | 0 (~) |
| connect | 556 | 528 -5.0% (~) | 0 -100.0% | 0 (~) | 0 (~) | 0 (~) | 0 (~) | 0 (~) |

#### Latency p50 (ms)

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| video-fanout | 0.52 | 0.50 -2.7% (~) | 0.51 +1.2% (~) | 0.50 -1.2% (~) | 0.49 -1.2% (~) | 0.47 -5.3% (~) | 0.48 +1.7% (~) | 0.64 +34.0% |
| audio-fanout | 8.19 | 7.68 -6.3% | 7.07 -7.9% (~) | 7.04 -0.5% (~) | 7.10 +0.9% (~) | 6.53 -8.1% | 6.01 -7.8% | 8.19 +36.2% |
| meeting | 0.21 | 0.19 -8.1% | 0.19 +0.0% (~) † | 0.20 +0.5% (~) | 0.19 -2.1% (~) | 0.17 -9.9% | 0.16 -5.2% | 0.24 +44.8% |
| idle | 18.18 | 16.77 -7.7% | 16.64 -0.8% (~) | 16.25 -2.3% (~) | 15.94 -2.0% (~) | 15.29 -4.0% | 12.86 -15.9% | 17.54 +36.3% |

#### Latency p99 (ms)

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| video-fanout | 3.89 | 3.69 -4.9% (~) | 3.66 -0.9% (~) | 3.66 +0.0% (~) | 3.28 -10.5% | 3.09 -5.9% | 2.98 -3.6% (~) | 4.29 +44.1% |
| audio-fanout | 13.50 | 12.67 -6.2% | 11.01 -13.1% (~) | 10.94 -0.6% (~) | 11.07 +1.2% (~) | 10.11 -8.7% (~) | 9.28 -8.2% | 14.53 +56.6% |
| meeting | 0.65 | 0.59 -9.3% | 0.59 +0.7% (~) † | 0.60 +1.4% (~) | 0.55 -8.0% | 0.50 -8.7% (~) | 0.47 -6.0% | 0.64 +34.2% |
| idle | 28.54 | 25.86 -9.4% | 25.34 -2.0% (~) | 25.09 -1.0% (~) | 25.21 +0.5% (~) | 23.17 -8.1% | 22.14 -4.4% (~) | 28.80 +30.1% |

#### Latency p99.9 (ms)

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| video-fanout | 4.74 | 4.48 -5.4% (~) | 4.45 -0.7% (~) | 4.48 +0.7% (~) | 4.16 -7.1% (~) | 3.82 -8.1% | 3.62 -5.4% (~) | 5.02 +38.9% |
| audio-fanout | 15.17 | 14.08 -7.2% (~) | 12.80 -9.1% | 12.61 -1.5% (~) | 13.25 +5.1% (~) | 11.97 -9.7% (~) | 11.58 -3.2% (~) | 17.28 +49.2% |
| meeting | 1.18 | 1.05 -10.8% (~) | 1.13 +6.8% (~) † | 1.11 -1.4% (~) | 0.98 -11.9% | 0.82 -15.9% (~) | 0.71 -13.6% (~) | 1.14 +60.8% |
| idle | 29.57 | 27.14 -8.2% (~) | 26.11 -3.8% (~) | 25.47 -2.5% (~) | 26.37 +3.5% (~) | 23.68 -10.2% | 22.53 -4.9% (~) | 29.95 +33.0% |

#### Connections per second

| scenario | base | notrace | udp | streams | shared | dist | jemalloc | moq-dev |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| connect | 4,725 | 4,804 +1.7% | 4,738 -1.4% | 5,560 +17.3% | 5,512 -0.9% (~) | 5,908 +7.2% (~) | 6,309 +6.8% | 10,797 +71.1% |

### Tried and dropped

These experiments ran in two earlier sessions, on older revisions. Their results files are not published. Compare these numbers only with each other. Each side has 5 runs, unless a line says otherwise.

- **Write a subgroup header together with its first object.** This saves one write per group. CPU per object changed by -1.1% in `audio-fanout` and +1.6% in `video-fanout`, both within noise, as was latency. quinn may already pack both writes into one packet. We did not check that.
- **mimalloc instead of jemalloc.** We preloaded each allocator into the same binary. mimalloc used 2.4% more CPU per object in `audio-fanout` and 2.9% more in `meeting`. Its RSS was 6.1% higher in `video-fanout`, 1.2% higher in `meeting`, and 2.3% lower in `audio-fanout`.
- **jemalloc with 4 arenas, and with a 1 s decay as well.** Both were meant to lower RSS. Four arenas left it within noise. With the shorter decay it fell by 3.0% in `audio-fanout` and stayed within noise in `video-fanout`. CPU per object was within noise for both. This gain does not justify a setting.
- **Thin LTO instead of fat LTO.** Thin LTO gave most of the gain. Against thin, fat LTO made the binary 8.4% smaller and used 1.6% less CPU per object in `audio-fanout` and 2.0% less in `meeting`. In `video-fanout` and `idle` the difference is within noise. We chose fat LTO because only the published images pay for its longer build.
