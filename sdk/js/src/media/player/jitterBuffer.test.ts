import { expect, test } from '@playwright/test'
import { JitterBuffer } from './jitterBuffer'
import { seededRandom } from '../../testing/seededRandom'
import type { MediaKind } from './trackContext'

const MICROS_PER_MILLI = 1_000
const ARRIVAL_INTERVAL_MS = 20

function observeArrivals(buffer: JitterBuffer): void {
  const delaysMs = [0, ...Array<number>(94).fill(50), ...Array<number>(5).fill(500)]
  delaysMs.forEach((delayMs, index) => {
    const captureMs = index * ARRIVAL_INTERVAL_MS
    buffer.observe('audio', captureMs * MICROS_PER_MILLI, captureMs + delayMs)
  })
}

test('by default the spread reaches the slowest arrival', () => {
  // Arrange
  const buffer = new JitterBuffer({ minimumMs: 0, maximumMs: Number.POSITIVE_INFINITY })

  // Act
  observeArrivals(buffer)

  // Assert
  expect(buffer.spreadMs()).toBe(500)
})

test('a quantile below 1 leaves the slowest arrivals out of the spread', () => {
  // Arrange
  const buffer = new JitterBuffer({ minimumMs: 0, maximumMs: Number.POSITIVE_INFINITY, arrivalQuantile: 0.95 })

  // Act
  observeArrivals(buffer)

  // Assert
  expect(buffer.spreadMs()).toBe(50)
})

const OUTPUT_LATENCY_MS = 200
const OUTPUT_FLOOR_MS = 220

test('a maximum above the output floor caps the target', () => {
  // Arrange
  const buffer = new JitterBuffer({ minimumMs: 0, maximumMs: 300 })
  observeArrivals(buffer)

  // Act
  const targetMs = buffer.targetMs(OUTPUT_LATENCY_MS, OUTPUT_FLOOR_MS)

  // Assert
  expect(targetMs).toBe(300)
})

test('a maximum below the output floor gives way to it', () => {
  // Arrange
  const buffer = new JitterBuffer({ minimumMs: 0, maximumMs: 40 })
  observeArrivals(buffer)

  // Act
  const targetMs = buffer.targetMs(OUTPUT_LATENCY_MS, OUTPUT_FLOOR_MS)

  // Assert
  expect(targetMs).toBe(OUTPUT_FLOOR_MS)
})

test('the seldom audio of a silence keeps its delay in the spread of a steady picture', () => {
  // Arrange
  const buffer = new JitterBuffer({ minimumMs: 0, maximumMs: Number.POSITIVE_INFINITY, arrivalQuantile: 0.95 })

  // Act
  for (let elapsedMs = 0; elapsedMs < 10_000; elapsedMs += 40) {
    buffer.observe('video', elapsedMs * 1_000, elapsedMs + 50)
    if (elapsedMs % 400 === 0) {
      buffer.observe('audio', elapsedMs * 1_000, elapsedMs + 90)
    }
  }

  // Assert
  expect(buffer.spreadMs()).toBe(40)
})

type ReferenceArrival = { atMs: number; captureMicros: number; delayMs: number; kind: MediaKind; paces: boolean }

function referenceFastest(arrivals: ReferenceArrival[], kind?: MediaKind): number | undefined {
  const matching = arrivals.filter((arrival) => arrival.paces && (kind === undefined || arrival.kind === kind))
  return matching.length === 0 ? undefined : Math.min(...matching.map((arrival) => arrival.delayMs))
}

function referenceSortedDelaysMs(arrivals: ReferenceArrival[], kind: MediaKind, paced = false): number[] {
  return arrivals
    .filter((arrival) => (!paced || arrival.paces) && arrival.kind === kind)
    .map((arrival) => arrival.delayMs)
    .sort((left, right) => left - right)
}

function referenceMedian(arrivals: ReferenceArrival[], kind: MediaKind): number | undefined {
  const delaysMs = referenceSortedDelaysMs(arrivals, kind)
  return delaysMs.length === 0 ? undefined : delaysMs[Math.floor(delaysMs.length / 2)]
}

function referenceSlowest(arrivals: ReferenceArrival[], kind: MediaKind, quantile: number): number {
  const delaysMs = referenceSortedDelaysMs(arrivals, kind, true)
  const index = Math.ceil(quantile * delaysMs.length) - 1
  return delaysMs[Math.max(0, index)] ?? Number.NEGATIVE_INFINITY
}

function referenceSpread(arrivals: ReferenceArrival[], quantile: number): number | undefined {
  const fastest = referenceFastest(arrivals)
  if (fastest === undefined) {
    return undefined
  }
  return (
    Math.max(referenceSlowest(arrivals, 'audio', quantile), referenceSlowest(arrivals, 'video', quantile)) - fastest
  )
}

function seededArrivals(): ReferenceArrival[] {
  const random = seededRandom(0x5eed)
  const arrivals: ReferenceArrival[] = []
  let atMs = 0
  for (let index = 0; index < 240; index += 1) {
    atMs += random() * 60
    const delayMs = random() < 0.85 ? random() * 80 : 300 + random() * 700
    const captureMicros = Math.round((atMs - delayMs) * MICROS_PER_MILLI)
    arrivals.push({
      atMs,
      captureMicros,
      delayMs: atMs - captureMicros / MICROS_PER_MILLI,
      kind: random() < 0.6 ? 'audio' : 'video',
      paces: random() >= 0.15
    })
  }
  return arrivals
}

for (const quantile of [1, 0.95, 0.5]) {
  test(`delay statistics match the reference implementation at quantile ${quantile}`, () => {
    // Arrange
    const arrivals = seededArrivals()
    const buffer = new JitterBuffer({ minimumMs: 0, maximumMs: Number.POSITIVE_INFINITY, arrivalQuantile: quantile })

    // Act
    for (const arrival of arrivals) {
      buffer.observe(arrival.kind, arrival.captureMicros, arrival.atMs, arrival.paces)
    }

    // Assert
    expect(buffer.fastestDelayMs()).toBe(referenceFastest(arrivals))
    expect(buffer.fastestDelayMs('audio')).toBe(referenceFastest(arrivals, 'audio'))
    expect(buffer.fastestDelayMs('video')).toBe(referenceFastest(arrivals, 'video'))
    expect(buffer.medianDelayMs('audio')).toBe(referenceMedian(arrivals, 'audio'))
    expect(buffer.medianDelayMs('video')).toBe(referenceMedian(arrivals, 'video'))
    expect(buffer.spreadMs()).toBe(referenceSpread(arrivals, quantile))
  })
}
