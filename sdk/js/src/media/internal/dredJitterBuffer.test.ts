import { expect, test } from '@playwright/test'
import { seededRandom } from '../../testing/seededRandom'
import {
  ARRIVAL_WINDOW_MS,
  type DredFrame,
  DredJitterBuffer,
  QUIET_AFTER_CONCEALED,
  RESYNC_AFTER_LATE
} from './dredJitterBuffer'

const DELAY_MS = 100
const FRAME_MICROS = 20_000
const FRAME_MS = FRAME_MICROS / 1_000
/// A capture clock in Unix microseconds, as LOC timestamps are.
const T0 = 1_766_000_000_000_000

type Arrival = { frame: number; atMs: number }
type Taken = DredFrame & { atMs: number }

const captureOf = (frame: number) => T0 + frame * FRAME_MICROS
const frameOf = (captureMicros: number) => Math.round((captureMicros - T0) / FRAME_MICROS)
const payload = (frame: number) => Uint8Array.of(frame & 0xff, frame >> 8)

function push(buffer: DredJitterBuffer, { frame, atMs }: Arrival): void {
  buffer.push({ captureMicros: captureOf(frame), durationMicros: FRAME_MICROS, packet: payload(frame) }, atMs)
}

/// Feeds the arrivals and calls `take` at each of `takesMs`, in time order,
/// pushes first at equal times.
function run(buffer: DredJitterBuffer, arrivals: Arrival[], takesMs: number[]): Taken[] {
  const events = [
    ...arrivals.map((arrival) => ({ atMs: arrival.atMs, order: 0, arrival })),
    ...takesMs.map((atMs) => ({ atMs, order: 1, arrival: undefined }))
  ].sort((a, b) => a.atMs - b.atMs || a.order - b.order)
  return events.flatMap(({ atMs, arrival }) => {
    if (arrival) {
      push(buffer, arrival)
      return []
    }
    return buffer.take(atMs).map((frame) => ({ ...frame, atMs }))
  })
}

const summary = (frames: DredFrame[]) =>
  frames.map((frame) =>
    frame.kind === 'recover'
      ? `${frameOf(frame.captureMicros)} recover ${frame.offsetMicros / FRAME_MICROS}`
      : `${frameOf(frame.captureMicros)} ${frame.kind}`
  )

const every = (fromMs: number, toMs: number, stepMs: number) =>
  Array.from({ length: Math.floor((toMs - fromMs) / stepMs) + 1 }, (_, index) => fromMs + index * stepMs)

test('the first packet plays the delay after it arrives', () => {
  // Arrange
  const buffer = new DredJitterBuffer(DELAY_MS)
  push(buffer, { frame: 0, atMs: 5_000 })

  // Act
  const early = buffer.take(5_000 + DELAY_MS - 1)
  const due = buffer.take(5_000 + DELAY_MS)

  // Assert
  expect(early).toEqual([])
  expect(summary(due)).toEqual(['0 packet'])
  expect(due[0]).toMatchObject({ durationMicros: FRAME_MICROS, packet: payload(0) })
})

test('a lost frame is rebuilt from the DRED of the next packet that arrived by its playout time', () => {
  // Arrange: frames 1 and 2 are lost
  const buffer = new DredJitterBuffer(DELAY_MS)
  run(
    buffer,
    [0, 3].map((frame) => ({ frame, atMs: 1_000 + frame * FRAME_MS })),
    []
  )

  // Act
  const frames = buffer.take(1_000 + DELAY_MS + 3 * FRAME_MS)

  // Assert
  expect(summary(frames)).toEqual(['0 packet', '1 recover 2', '2 recover 1', '3 packet'])
  expect(frames[1]).toMatchObject({ from: payload(3), durationMicros: FRAME_MICROS })
})

test('a packet that arrives out of order before its playout time plays itself', () => {
  // Arrange: frame 1 arrives after frame 2, just before it is due
  const buffer = new DredJitterBuffer(DELAY_MS)
  const arrivals = [
    { frame: 0, atMs: 1_000 },
    { frame: 2, atMs: 1_040 },
    { frame: 1, atMs: 1_000 + DELAY_MS + FRAME_MS }
  ]

  // Act
  const frames = run(buffer, arrivals, every(1_000, 1_000 + DELAY_MS + 2 * FRAME_MS, 1))

  // Assert
  expect(summary(frames)).toEqual(['0 packet', '1 packet', '2 packet'])
})

test('a packet that arrives after its frame played is dropped', () => {
  // Arrange: frame 1 arrives one millisecond after it was due
  const buffer = new DredJitterBuffer(DELAY_MS)
  const arrivals = [
    { frame: 0, atMs: 1_000 },
    { frame: 2, atMs: 1_040 },
    { frame: 1, atMs: 1_000 + DELAY_MS + FRAME_MS + 1 }
  ]

  // Act
  const frames = run(buffer, arrivals, every(1_000, 1_000 + DELAY_MS + 2 * FRAME_MS, 1))

  // Assert
  expect(summary(frames)).toEqual(['0 packet', '1 recover 1', '2 packet'])
})

test('a frame further than the delay before the next packet is concealed', () => {
  // Arrange: frames 1 to 6 are lost, so frame 1 is 120 ms before frame 7
  const buffer = new DredJitterBuffer(DELAY_MS)
  const arrivals = [0, 7].map((frame) => ({ frame, atMs: 1_000 + frame * FRAME_MS }))

  // Act
  const frames = run(buffer, arrivals, every(1_000, 1_000 + DELAY_MS + 7 * FRAME_MS, 1))

  // Assert
  expect(summary(frames)).toEqual([
    '0 packet',
    '1 conceal',
    '2 recover 5',
    '3 recover 4',
    '4 recover 3',
    '5 recover 2',
    '6 recover 1',
    '7 packet'
  ])
})

test('a duplicate packet plays once', () => {
  // Arrange
  const buffer = new DredJitterBuffer(DELAY_MS)
  const arrivals = [
    { frame: 0, atMs: 1_000 },
    { frame: 1, atMs: 1_020 },
    { frame: 1, atMs: 1_021 }
  ]

  // Act
  const frames = run(buffer, arrivals, every(1_000, 1_000 + DELAY_MS + FRAME_MS, 1))

  // Assert
  expect(summary(frames)).toEqual(['0 packet', '1 packet'])
})

test('the playout goes quiet after concealing and resumes on its clock when packets return', () => {
  // Arrange: the publisher sends frames 0 to 4, stops for a second, then sends from frame 55 on
  const buffer = new DredJitterBuffer(DELAY_MS)
  const sent = (frames: number[]) => frames.map((frame) => ({ frame, atMs: 1_000 + frame * FRAME_MS }))
  const beforeStop = run(buffer, sent([0, 1, 2, 3, 4]), every(1_000, 1_000 + DELAY_MS + 30 * FRAME_MS, FRAME_MS))

  // Act
  const quietDueMs = buffer.nextDueMs()
  const resumed = run(buffer, sent([55, 56]), [1_000 + DELAY_MS + 56 * FRAME_MS])

  // Assert: the frames before 50 are further than the delay from packet 55 and stay quiet
  expect(summary(beforeStop).slice(5)).toEqual(
    every(5, 5 + QUIET_AFTER_CONCEALED - 1, 1).map((frame) => `${frame} conceal`)
  )
  expect(quietDueMs).toBeUndefined()
  expect(summary(resumed)).toEqual([
    '50 recover 5',
    '51 recover 4',
    '52 recover 3',
    '53 recover 2',
    '54 recover 1',
    '55 packet',
    '56 packet'
  ])
})

test('a burst released after a stall plays its newest packets on the same clock', () => {
  // Arrange: the network holds frames 10 to 29 and releases them at once with frame 30
  const buffer = new DredJitterBuffer(DELAY_MS)
  const arrivals = Array.from({ length: 50 }, (_, frame) => ({
    frame,
    atMs: 1_000 + Math.max(frame, frame >= 10 && frame < 30 ? 30 : 0) * FRAME_MS
  }))

  // Act
  const frames = run(buffer, arrivals, every(1_000, 2_200, 1))

  // Assert: frames 25 to 49 play as packets, each due 100 ms after it was sent
  const played = frames.filter((frame) => frame.kind === 'packet' && frameOf(frame.captureMicros) >= 25)
  expect(played.map((frame) => frameOf(frame.captureMicros))).toEqual(every(25, 49, 1))
  for (const frame of played) {
    expect(frame.atMs).toBe(1_000 + frameOf(frame.captureMicros) * FRAME_MS + DELAY_MS)
  }
})

test('the playout follows a publisher that fell behind once its earlier arrivals age out', () => {
  // Arrange: from frame 50 on every packet arrives 500 ms later than before
  const buffer = new DredJitterBuffer(DELAY_MS)
  const shiftMs = 500
  const arrivals = Array.from({ length: 300 }, (_, frame) => ({
    frame,
    atMs: 1_000 + frame * FRAME_MS + (frame >= 50 ? shiftMs : 0)
  }))

  // Act
  const frames = run(buffer, arrivals, every(1_000, 1_000 + 299 * FRAME_MS + shiftMs + DELAY_MS, 1))

  // Assert: packets play again once the window holds only late arrivals, each 100 ms after it arrived
  const resumedAtMs = 1_000 + 50 * FRAME_MS + shiftMs + ARRIVAL_WINDOW_MS + RESYNC_AFTER_LATE * FRAME_MS
  const after = frames.filter((frame) => frame.atMs > resumedAtMs + DELAY_MS)
  expect(after.length).toBeGreaterThan(0)
  for (const frame of after) {
    expect(frame.kind).toBe('packet')
    expect(frame.atMs).toBe(1_000 + frameOf(frame.captureMicros) * FRAME_MS + shiftMs + DELAY_MS)
  }
})

/// The frames the buffer plays for `arrivals`, worked out frame by frame:
/// the playout starts at the first arrival, frame k is decided by the first
/// take at or after its due time from the packets pushed by then, and
/// concealment plays only `QUIET_AFTER_CONCEALED` frames in a row.
function expectedFrames(arrivals: Arrival[], takesMs: number[]): string[] {
  const first = arrivals.reduce((earliest, arrival) => (arrival.atMs < earliest.atMs ? arrival : earliest))
  const offsetMs = first.atMs - captureOf(first.frame) / 1_000 + DELAY_MS
  const dueMs = (frame: number) => captureOf(frame) / 1_000 + offsetMs
  const lastTakeMs = takesMs[takesMs.length - 1]
  const expected: string[] = []
  let concealedInRow = 0
  for (let frame = first.frame; dueMs(frame) <= lastTakeMs; frame += 1) {
    const decidedAtMs = takesMs.find((atMs) => atMs >= dueMs(frame))!
    const pushed = arrivals.filter((arrival) => arrival.atMs <= decidedAtMs)
    if (pushed.some((arrival) => arrival.frame === frame)) {
      concealedInRow = 0
      expected.push(`${frame} packet`)
      continue
    }
    const later = Math.min(...pushed.filter((arrival) => arrival.frame > frame).map((arrival) => arrival.frame))
    if ((later - frame) * FRAME_MS <= DELAY_MS) {
      concealedInRow = 0
      expected.push(`${frame} recover ${later - frame}`)
      continue
    }
    concealedInRow += 1
    if (concealedInRow <= QUIET_AFTER_CONCEALED) {
      expected.push(`${frame} conceal`)
    }
  }
  return expected
}

test('within the delay every packet plays, and a lost frame is rebuilt from the next packet in reach', () => {
  // Arrange: jitter below the delay, bursts of loss, outages, takes at uneven times
  const random = seededRandom(0xd7ed)
  for (let trial = 0; trial < 300; trial += 1) {
    const frames = 50 + Math.floor(random() * 250)
    const startMs = random() * 1e7
    const lossRate = [0, 0.05, 0.2, 0.5][Math.floor(random() * 4)]
    const outage = { from: Math.floor(random() * frames), length: Math.floor(random() * 80) }
    const maxJitterMs = [0, 1, FRAME_MS, DELAY_MS - 1][Math.floor(random() * 4)]
    const arrivals: Arrival[] = []
    let lost = false
    for (let frame = 0; frame < frames; frame += 1) {
      lost = random() < (lost ? 0.5 : lossRate)
      if (!lost && (frame < outage.from || frame >= outage.from + outage.length)) {
        arrivals.push({ frame, atMs: startMs + frame * FRAME_MS + random() * maxJitterMs })
      }
    }
    if (arrivals.length === 0) {
      continue
    }
    const takesMs: number[] = []
    for (
      let atMs = startMs;
      atMs < startMs + (frames + 20) * FRAME_MS;
      atMs += [1, 7, FRAME_MS, 45][Math.floor(random() * 4)]
    ) {
      takesMs.push(atMs)
    }

    // Act
    const taken = run(new DredJitterBuffer(DELAY_MS), arrivals, takesMs)

    // Assert
    expect(summary(taken), `run ${trial}`).toEqual(expectedFrames(arrivals, takesMs))
  }
})

test('after a lasting delay step every packet plays again once the window turns over', () => {
  // Arrange: random loss and jitter, then from a random frame every packet arrives later by more than the delay
  const random = seededRandom(0x5ec7)
  for (let trial = 0; trial < 100; trial += 1) {
    const startMs = random() * 1e7
    const stepFrame = 20 + Math.floor(random() * 100)
    const stepMs = DELAY_MS + FRAME_MS + random() * 2_000
    const arrivals: Arrival[] = []
    for (let frame = 0; frame < stepFrame + 400; frame += 1) {
      if (random() >= 0.1) {
        arrivals.push({ frame, atMs: startMs + frame * FRAME_MS + (frame >= stepFrame ? stepMs : 0) + random() * 5 })
      }
    }

    // Act
    const taken = run(
      new DredJitterBuffer(DELAY_MS),
      arrivals,
      every(startMs, startMs + (stepFrame + 420) * FRAME_MS + stepMs, 3)
    )

    // Assert: every packet arriving half a second after both the step and the window turning over plays itself
    const settledMs = startMs + stepFrame * FRAME_MS + Math.max(ARRIVAL_WINDOW_MS, stepMs) + 500
    const due = arrivals.filter((arrival) => arrival.atMs > settledMs).map((arrival) => `${arrival.frame} packet`)
    const played = summary(taken).filter((frame) => due.includes(frame))
    expect(played, `run ${trial}`).toEqual(due)
  }
})
