import { expect, test } from '@playwright/test'
import { seededRandom } from '../../testing/seededRandom'
import { type DredFrame, DredGapFiller, type DredPacket } from './dredGapFiller'

const REACH_MS = 100
const FRAME_MICROS = 20_000
const FRAME_MS = FRAME_MICROS / 1_000
/// A capture clock in Unix microseconds, as LOC timestamps are.
const T0 = 1_766_000_000_000_000

const captureOf = (frame: number) => T0 + frame * FRAME_MICROS
const frameOf = (captureMicros: number) => Math.round((captureMicros - T0) / FRAME_MICROS)
const payload = (frame: number) => Uint8Array.of(frame & 0xff, frame >> 8)
const packet = (frame: number): DredPacket => ({
  captureMicros: captureOf(frame),
  durationMicros: FRAME_MICROS,
  packet: payload(frame)
})

const summary = (frames: DredFrame[]) =>
  frames.map((frame) =>
    frame.kind === 'recover'
      ? `${frameOf(frame.captureMicros)} recover ${frame.offsetMicros / FRAME_MICROS}`
      : `${frameOf(frame.captureMicros)} packet`
  )

test('the first packet plays as it arrives', () => {
  // Arrange
  const filler = new DredGapFiller(REACH_MS)

  // Act
  const frames = filler.push(packet(0))

  // Assert
  expect(summary(frames)).toEqual(['0 packet'])
  expect(frames[0]).toMatchObject({ durationMicros: FRAME_MICROS, packet: payload(0) })
})

test('packets in order play one by one', () => {
  // Arrange
  const filler = new DredGapFiller(REACH_MS)

  // Act
  const frames = [0, 1, 2].flatMap((frame) => filler.push(packet(frame)))

  // Assert
  expect(summary(frames)).toEqual(['0 packet', '1 packet', '2 packet'])
})

test('a single gap is rebuilt from the packet after it in capture order', () => {
  // Arrange: frames 1 and 2 are lost
  const filler = new DredGapFiller(REACH_MS)

  // Act
  const frames = [0, 3].flatMap((frame) => filler.push(packet(frame)))

  // Assert
  expect(summary(frames)).toEqual(['0 packet', '1 recover 2', '2 recover 1', '3 packet'])
  expect(frames[1]).toMatchObject({ from: payload(3), durationMicros: FRAME_MICROS })
})

test('a gap longer than the reach drops its oldest frames and rebuilds the rest', () => {
  // Arrange: frames 1 to 6 are lost, and frame 1 is further than the reach from frame 7
  const filler = new DredGapFiller(REACH_MS)

  // Act
  const frames = [0, 7].flatMap((frame) => filler.push(packet(frame)))

  // Assert
  expect(summary(frames)).toEqual([
    '0 packet',
    '2 recover 5',
    '3 recover 4',
    '4 recover 3',
    '5 recover 2',
    '6 recover 1',
    '7 packet'
  ])
})

test('a packet older than the next expected frame is dropped', () => {
  // Arrange: frame 2 arrives before frame 1, and then a duplicate of frame 2
  const filler = new DredGapFiller(REACH_MS)
  const first = [0, 2].flatMap((frame) => filler.push(packet(frame)))

  // Act
  const late = filler.push(packet(1))
  const duplicate = filler.push(packet(2))
  const next = filler.push(packet(3))

  // Assert
  expect(summary(first)).toEqual(['0 packet', '1 recover 1', '2 packet'])
  expect(late).toEqual([])
  expect(duplicate).toEqual([])
  expect(summary(next)).toEqual(['3 packet'])
})

test('a packet without a finite capture time is ignored', () => {
  for (const captureMicros of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
    // Arrange
    const filler = new DredGapFiller(REACH_MS)

    // Act
    const ignored = filler.push({ ...packet(0), captureMicros })
    const frames = filler.push(packet(0))

    // Assert: the bad packet neither plays nor changes the expected next frame
    expect(ignored).toEqual([])
    expect(summary(frames)).toEqual(['0 packet'])
  }
})

test('a jump to a capture time far ahead does not step through the skipped frames', () => {
  // Arrange
  const filler = new DredGapFiller(REACH_MS)
  filler.push(packet(0))

  // Act
  const jumpedMicros = T0 + 10 ** 18
  const frames = filler.push({ captureMicros: jumpedMicros, durationMicros: FRAME_MICROS, packet: payload(1) })

  // Assert: the packet plays at once and only frames within its reach are rebuilt
  expect(frames.at(-1)).toMatchObject({ kind: 'packet', captureMicros: jumpedMicros })
  expect(frames.slice(0, -1).every((frame) => frame.kind === 'recover' && frame.offsetMicros <= REACH_MS * 1_000)).toBe(
    true
  )
  expect(frames.length).toBeLessThanOrEqual(1 + REACH_MS / FRAME_MS + 2)
})

test('a capture time finer than the float step does not spin on frames it cannot step through', () => {
  // Arrange: at this capture time the float step exceeds the frame length
  const hugeMicros = 10 ** 21
  const floatStepMicros = 131_072
  const filler = new DredGapFiller(REACH_MS)
  filler.push({ captureMicros: hugeMicros, durationMicros: FRAME_MICROS, packet: payload(0) })

  // Act
  const captureMicros = hugeMicros + 10 * floatStepMicros
  const frames = filler.push({ captureMicros, durationMicros: FRAME_MICROS, packet: payload(1) })

  // Assert
  expect(frames).toEqual([{ kind: 'packet', captureMicros, durationMicros: FRAME_MICROS, packet: payload(1) }])
})

test('random loss, reorder and large forward jumps keep output ordered and recover only within reach', () => {
  // Arrange: random losses, outages, duplicates, large forward jumps, and jitter that reorders arrivals
  const random = seededRandom(0xd7ed)
  for (let trial = 0; trial < 300; trial += 1) {
    const frames = 20 + Math.floor(random() * 80)
    const startMs = random() * 1e7
    const lossRate = [0, 0.05, 0.2, 0.5][Math.floor(random() * 4)]
    const outage = { from: Math.floor(random() * frames), length: Math.floor(random() * 30) }
    const maxJitterMs = [0, FRAME_MS / 2, FRAME_MS * 2, REACH_MS * 2][Math.floor(random() * 4)]
    const captures: number[] = []
    let grid = 0
    for (let frame = 0; frame < frames; frame += 1) {
      if (frame > 0 && random() < 0.1) {
        grid += [10, 1_000, 1_000_000, 1_000_000_000][Math.floor(random() * 4)]
      }
      captures.push(captureOf(grid))
      grid += 1
    }
    const arrivals: { frame: number; atMs: number }[] = []
    let lost = false
    for (let frame = 0; frame < frames; frame += 1) {
      lost = random() < (lost ? 0.5 : lossRate)
      if (lost || (frame >= outage.from && frame < outage.from + outage.length)) {
        continue
      }
      const atMs = startMs + frame * FRAME_MS + random() * maxJitterMs
      arrivals.push({ frame, atMs })
      if (random() < 0.05) {
        arrivals.push({ frame, atMs: atMs + 1 + random() * FRAME_MS })
      }
    }
    arrivals.sort((left, right) => left.atMs - right.atMs || left.frame - right.frame)
    const frameOfCapture = new Map(captures.map((capture, frame) => [capture, frame]))

    // Act
    const filler = new DredGapFiller(REACH_MS)
    const output: { frame: DredFrame; fromFrame: number }[] = []
    const received = new Map<number, Uint8Array>()
    const inOrder = new Set<number>()
    let newest = Number.NEGATIVE_INFINITY
    for (const arrival of arrivals) {
      if (arrival.frame > newest) {
        newest = arrival.frame
        inOrder.add(arrival.frame)
      }
      const sent: DredPacket = {
        captureMicros: captures[arrival.frame],
        durationMicros: FRAME_MICROS,
        packet: payload(arrival.frame)
      }
      received.set(arrival.frame, sent.packet)
      for (const frame of filler.push(sent)) {
        output.push({ frame, fromFrame: arrival.frame })
      }
    }

    // Assert: captures strictly increase, frames are received packets or rebuilds in reach, and in-order packets play once
    const problems: string[] = []
    const outputCaptures = output.map(({ frame }) => frame.captureMicros)
    for (let index = 1; index < outputCaptures.length; index += 1) {
      if (outputCaptures[index] <= outputCaptures[index - 1]) {
        problems.push(`capture ${outputCaptures[index]} does not increase after ${outputCaptures[index - 1]}`)
      }
    }
    for (const { frame, fromFrame } of output) {
      if (frame.kind === 'packet') {
        const playedFrame = frameOfCapture.get(frame.captureMicros)
        const sent = playedFrame === undefined ? undefined : received.get(playedFrame)
        if (playedFrame === undefined || !sent || !sameBytes(sent, frame.packet)) {
          problems.push(`packet ${frameOf(frame.captureMicros)} is not a received packet`)
        }
      } else {
        const sent = received.get(fromFrame)
        if (
          frame.offsetMicros <= 0 ||
          frame.offsetMicros > REACH_MS * 1_000 ||
          !sent ||
          !sameBytes(sent, frame.from) ||
          captures[fromFrame] - frame.captureMicros !== frame.offsetMicros
        ) {
          problems.push(`recover ${frameOf(frame.captureMicros)} is not within reach of packet ${fromFrame}`)
        }
      }
    }
    const playedPackets = output
      .filter(({ frame }) => frame.kind === 'packet')
      .map(({ frame }) => frameOfCapture.get(frame.captureMicros)!)
      .sort((left, right) => left - right)
    if (JSON.stringify(playedPackets) !== JSON.stringify([...inOrder].sort((left, right) => left - right))) {
      problems.push(`in-order packets [${[...inOrder]}] played as [${playedPackets}]`)
    }
    expect(problems, `run ${trial}`).toEqual([])
  }
})

function sameBytes(left: Uint8Array, right: Uint8Array): boolean {
  return left.length === right.length && left.every((byte, index) => byte === right[index])
}
