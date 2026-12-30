# `playout` Architecture

## Status
Living document. Update alongside any change to `crates/playout` or the browser player's timing decisions it mirrors.

## Scope
`crates/playout` is the shared playback core of the iOS and Android SDKs. It decides when a sample plays, whether a chunk is dropped or concealed, and which rendition to take. It does no I/O, spawns nothing, and never reads a clock: every time is an argument, and the only dependency is `proptest` as a dev-dependency.

The browser player (`sdk/js/src/media/player`) schedules audio chunks into an `AudioContext`. Here the audio device pulls PCM through `LivePlayout::render_audio(out, heard_at)`; `heard_at` is the local time at which the first sample reaches the speaker. The crate ports the decisions and constants, not the scheduling, timers, `AudioContext` handling, or warm-up polling.

## Modules

| Module | Responsibility |
| --- | --- |
| `time` | `CaptureTime` and `LocalTime`, i64 microseconds with saturating signed differences. |
| `jitter_buffer` | Arrival delays of the last 10 s per kind, fastest delay, spread, and the policy-clamped target. |
| `audio_buffer` | Pulled PCM queue and render loop: ordered chunks, late/duplicate refusal, drop-oldest queue overflow, catch-up shedding with crossfade, gapless continuation, concealment, silence, format restart. |
| `audio_buffer/prepare` | What an arriving chunk goes through before it is queued: compression by whole periods, the period kept for concealment, interleaved PCM. |
| `splice` | Crossfade weight, waveform-similarity stretch, and periodic tail extraction and fade, ported from `audioSplice.ts`. |
| `live_playout` | `LivePlayout`: the one clock offset, warm-up, audio master / video master, catch-up, skip, pause, reset. |
| `adaptive_bitrate` | `bitrateLadder`, `capLadderToHeight`, `renditionAboveHeight`, and `AdaptiveBitrate`. |
| `stats` | `PlayoutStats` snapshot. |

## State

The clock and warm-up are one enum, not several booleans:

```mermaid
stateDiagram-v2
    [*] --> WarmingUp
    WarmingUp --> Running: warm_at reached / first audio arrives
    WarmingUp --> Paused: set_paused(true)
    Running --> Paused: set_paused(true)
    Running --> WarmingUp: set_paused(false) with audio history
    Running --> WarmingUp: reset()
    Paused --> Running: set_paused(false) without audio history
    Paused --> WarmingUp: set_paused(false) with audio history
```

Inside the pulled audio buffer, each rendered frame is chosen in this order. Before starting a chunk, a front chunk whose due time passed by more than the maximum catch-up is dropped when newer audio is queued, and the buffer keeps dropping past-due front chunks while newer audio remains; dropped chunks do not move the clock.

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Playing: front chunk due
    Ended --> Playing: front chunk due or within 100 ms
    Ended --> Concealing: no chunk may start
    Ended --> Idle: nothing to repeat
    Concealing --> Playing: chunk due, crossfade from the repeated period
    Concealing --> Faded: 300 ms fade finished
    Faded --> Playing: chunk due
    Playing --> Ended: chunk exhausted
    Idle --> Silence: a silent mark takes effect
    Ended --> Silence: a silent mark takes effect
    Concealing --> Silence: a silent mark takes effect
    Faded --> Silence: a silent mark takes effect
    Playing --> Silence: chunk exhausted after a silent mark was shed
    Silence --> Playing: next chunk due (held-back head cut, no drift)
```

## Invariants
- **One clock.** `Running` owns one offset, `LocalTime - CaptureTime`; `Clock::due_at(capture) = capture + offset`.
- **The excess counts what the clock has yet to take.** A stretched or compressed chunk moves the clock only when the chunk after it starts, so the excess over the target is the clock's buffer plus the output minus source time of the playing and queued sound. Sound before a silent mark is left out, as the pause absorbs it.
- **Audio is master while it plays.** With no audible audio, video is master: a late frame moves the clock to now and arriving frames shed excess; while audio plays, a late video frame never moves the clock: it is shown at once when newer than the last one shown, and `VideoDue::Late` otherwise.
- **A silent buffer still reaches its target.** Once a silent mark plays with no sound queued behind it, each further mark moves a clock short of the target later.
- **Pulled rendering is real-time safe.** `render_audio` fills every element of `out` (zeros in paused, warming-up, empty, and unknown-format states), neither allocates nor frees, never panics, and does bounded work. Chunk buffers, tails, crossfade scratch, the queue and recycle pool are preallocated when the audio format is set.
- **Too far behind drops the oldest audio.** An excess above the 400 ms maximum catch-up drops at most that much playing time of queued audio from the front, moves the clock back by exactly the dropped source time, and crossfades from the tail of what was playing into what follows; when a silent mark was among what was dropped, silence follows instead. The newest arriving audio is kept, a full queue drops its oldest chunk, and shed time counts each dropped microsecond once.
- **Format is explicit.** The caller renders at `audio_format()`; a chunk with another sample rate or channel count restarts the audio buffer.
- **Capture time goes back at most the contiguous tolerance.** A chunk that continues the last one and overlaps it by at most 100 ms plays whole, and the clock takes the difference. A longer overlap, or one after a break or a silence, is cut before it plays.
- **Late and duplicate chunks are refused.** The audio buffer holds the newest accepted capture time and refuses a chunk that is not newer. A format change keeps it; a flush clears it.
- **Audio arrivals are recorded once.** `push_audio` alone records an audio arrival for the jitter buffer; `video_arrived` records video only, so a caller cannot record the same audio arrival twice.
- **Silence is not loss.** A `silent` marker starts silence until the next chunk: no concealment, no break. Concealment only counts as concealed time when sound resumes or the stream flushes.
- **Warm-up is bounded.** At most 400 ms; it ends early when audio arrives.

## Constants and reasons

| Constant | Value | Reason |
| --- | --- | --- |
| Jitter window | 10 s | Arrival spread reflects the recent network, not the whole session. |
| Warm-up limit | 400 ms | No audio yet: wait at most this long before opening on video. |
| Catch-up excess | 20 ms | Ignore small buffer error; play up to 10 % faster above target + 20 ms and 10 % slower below target - 20 ms. |
| Catch-up rate | 1.1 | At most 10 % speed change, inaudible with waveform-similarity stretch. |
| Max catch-up | 400 ms | Larger excess drops the oldest queued audio instead of stretching; newer audio is kept. |
| Opening audio spread | 150 ms | Audio-only opening covers arrival jitter before the 10 s window settles. |
| Contiguous tolerance | 100 ms | Capture timestamps are ms-precise and device timing varies; within this distance chunks continue sample-for-sample and the difference moves the clock. |
| Crossfade | 5 ms | Joins after a skip or concealment without a click. |
| Queue limit | the minimum buffer or 10 s, whichever is larger, plus 5 s; at most 6000 chunks | Above any target that can be asked for, so a long buffer still plays; the count bounds the memory of tiny chunks. |
| Pitch period search | 2.5–10 ms | Waveform-similarity stretch only where a repeating period exists; similarity at least 0.8. |
| Concealment fade | 300 ms | Repeat the last period fading out, then silence. |
| Position stale | 1 s | Audio position stays usable without new chunks for one second. |
| Throughput window / recent lag | 2 s / 1 s | Bitrate decision uses recent delivery only; taking the least lag in a window ignores one large keyframe. |
| Settle / up hold | 3 s / 10 s, doubling to 120 s, halving after 60 s calm | A failed step up slows the next raise; caps at 20 s failed-up memory. |
| Raise block | 10 s | Do not jump to a raised ceiling shortly after congestion. |
| Excess lag | 400 ms | Excess least lag before a step down. |

## Differences from the browser player
- Audio is pulled, not scheduled ahead: no `AudioContext`, timers, render-quantum polling, or warm-up timer callbacks.
- The device latency is supplied once through `set_output_latency`; the browser's 20 ms scheduling lead is not added to the target. Target is `spread + device latency` within `BufferPolicy`, with a floor of audio output needs while audio plays.
- `BufferPolicy` has minimum and maximum; the browser's optional `arrivalQuantile` and latency tolerance setting are not present.
- The browser's `AudioVideoSync`, `CatchUp`, `LateSamples`, datagram-video pacing, volume, audio level, and input-capture switches are not part of this crate's fixed API. The fixed API exposes one catch-up rule, shows late video at once, and counts every video arrival in the target spread.
- While the source stays silent, this crate also moves a clock short of its target later; the browser only moves it earlier.
- Compression joins are computed when a chunk arrives, so the audio callback only copies, crossfades, or repeats bounded data. When too far behind, this crate drops the oldest queued audio and keeps the newest; the browser skips the arriving chunk.
