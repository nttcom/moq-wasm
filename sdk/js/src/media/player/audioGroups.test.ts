import { expect, test } from '@playwright/test'
import { buildLocHeader } from '../internal/testing/locHeader'
import { AudioGroups } from './audioGroups'
import { FakeMediaEnvironment } from './testing/fakeMediaEnvironment'

const MICROS_PER_SECOND = 1_000_000
const MICROS_PER_MILLI = 1_000
const ARRIVAL_LAG_MS = 300

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function seconds(value: number): number {
  return value * MICROS_PER_SECOND
}

function everyTwoSeconds(): AudioGroups {
  const audio = new AudioGroups()
  for (const [groupId, startSeconds] of [
    [5n, 10],
    [6n, 12],
    [7n, 14],
    [8n, 16]
  ] as const) {
    audio.record(groupId, buildLocHeader({ timestampMicros: seconds(startSeconds) }))
  }
  return audio
}

function recordLive(audio: AudioGroups, groupId: bigint): number {
  const captureMicros = (environment.nowMs - ARRIVAL_LAG_MS) * MICROS_PER_MILLI
  audio.record(groupId, buildLocHeader({ timestampMicros: captureMicros }))
  return captureMicros
}

test('audio groups share the video group IDs while each starts within 0.5 s of the video group with its ID', () => {
  // Arrange
  const audio = new AudioGroups()
  audio.record(5n, buildLocHeader({ timestampMicros: seconds(10.5) }))
  audio.record(6n, buildLocHeader({ timestampMicros: seconds(11.7) }))
  audio.record(7n, buildLocHeader({ timestampMicros: seconds(20) }))
  const videoStarts = new Map([
    [5n, seconds(10)],
    [6n, seconds(12)]
  ])

  // Act
  const shared = audio.sharesVideoIds((groupId) => videoStarts.get(groupId))

  // Assert
  expect(shared).toBe(true)
})

test('an audio group that starts more than 0.5 s from the video group with its ID shows the IDs are not shared', () => {
  // Arrange
  const audio = new AudioGroups()
  audio.record(5n, buildLocHeader({ timestampMicros: seconds(10) }))
  audio.record(6n, buildLocHeader({ timestampMicros: seconds(12.6) }))
  const videoStarts = new Map([
    [5n, seconds(10)],
    [6n, seconds(12)]
  ])

  // Act
  const shared = audio.sharesVideoIds((groupId) => videoStarts.get(groupId))

  // Assert
  expect(shared).toBe(false)
})

test('with no group ID known in both tracks, sharing is what the caller assumes', () => {
  // Arrange
  const audio = new AudioGroups()
  audio.record(500n, buildLocHeader({ timestampMicros: seconds(10) }))

  // Act
  const byDefault = audio.sharesVideoIds(() => undefined)
  const assumedApart = audio.sharesVideoIds(() => undefined, false)

  // Assert
  expect([byDefault, assumedApart]).toEqual([true, false])
})

test('the audio up to a time is closed once the newest audio group started at or after it', () => {
  // Arrange
  const audio = everyTwoSeconds()

  // Act
  const closed = [seconds(15.9), seconds(16), seconds(16.1)].map((until) => audio.closedUntil(until))

  // Assert
  expect(closed).toEqual([true, true, false])
})

test('no audio is closed while the newest audio group has no known start', () => {
  // Arrange
  const empty = new AudioGroups()
  const knownById = new AudioGroups()
  knownById.recordLiveGroup(3n)

  // Act / Assert
  expect([empty.closedUntil(0), knownById.closedUntil(0)]).toEqual([false, false])
})

test('a window is covered from the last audio group started by its start to the last one started before its end', () => {
  // Arrange
  const audio = everyTwoSeconds()

  // Act
  const across = audio.covering(seconds(12.5), seconds(15))
  const onStarts = audio.covering(seconds(12), seconds(14))

  // Assert
  expect(across).toEqual({ start: 6n, end: 7n })
  expect(onStarts).toEqual({ start: 6n, end: 6n })
})

test('a window that starts before the oldest audio group is covered from the oldest', () => {
  // Arrange
  const audio = everyTwoSeconds()

  // Act
  const range = audio.covering(seconds(5), seconds(11))

  // Assert
  expect(range).toEqual({ start: 5n, end: 5n })
})

test('the newest audio group, still open, covers no window', () => {
  // Arrange
  const audio = everyTwoSeconds()

  // Act
  const range = audio.covering(seconds(16.5), seconds(20))

  // Assert
  expect(range).toEqual({ start: 7n, end: 7n })
})

test('a window that ends before any audio group starts is covered by none', () => {
  // Arrange
  const audio = everyTwoSeconds()

  // Act
  const early = audio.covering(seconds(5), seconds(9))
  const unknown = new AudioGroups().covering(seconds(5), seconds(9))

  // Assert
  expect([early, unknown]).toEqual([undefined, undefined])
})

test('audio groups recorded out of ID order cover a window by their IDs', () => {
  // Arrange
  const audio = new AudioGroups()
  for (const [groupId, startSeconds] of [
    [6n, 12],
    [7n, 14],
    [5n, 10],
    [8n, 16]
  ] as const) {
    audio.record(groupId, buildLocHeader({ timestampMicros: seconds(startSeconds) }))
  }

  // Act
  const range = audio.covering(seconds(14.5), seconds(15))

  // Assert
  expect(range).toEqual({ start: 7n, end: 7n })
})

test('audio groups that started more than twice the relay cache lifetime before the newest audio cover no window', () => {
  // Arrange: the relay keeps groups for 60 s, and each group arrives live with the same 300 ms delay
  const audio = new AudioGroups()
  for (const [groupId, startSeconds] of [
    [1n, 100],
    [2n, 110],
    [3n, 225],
    [4n, 230]
  ] as const) {
    environment.advanceTo(seconds(startSeconds) / MICROS_PER_MILLI + ARRIVAL_LAG_MS)
    audio.record(groupId, buildLocHeader({ timestampMicros: seconds(startSeconds) }))
  }

  // Act
  const forgotten = audio.covering(seconds(100), seconds(109))
  const kept = audio.covering(seconds(100), seconds(111))

  // Assert: group 2 started exactly 120 s before the newest audio
  expect(forgotten).toBeUndefined()
  expect(kept).toEqual({ start: 2n, end: 2n })
})

test('a far-future audio timestamp is not a group start and does not forget retained starts', () => {
  // Arrange: two live audio groups, then one group with a timestamp an hour ahead
  const audio = new AudioGroups()
  const firstStartMicros = 1_759_924_100_000 * MICROS_PER_MILLI
  const firstStartMs = firstStartMicros / MICROS_PER_MILLI
  environment.advanceTo(firstStartMs + ARRIVAL_LAG_MS)
  audio.record(5n, buildLocHeader({ timestampMicros: firstStartMicros }))
  environment.advanceTo(firstStartMs + 1_000 + ARRIVAL_LAG_MS)
  audio.record(6n, buildLocHeader({ timestampMicros: firstStartMicros + seconds(1) }))

  // Act: a far-future timestamp arrives for group 7
  environment.advanceTo(firstStartMs + 2_000 + ARRIVAL_LAG_MS)
  audio.record(7n, buildLocHeader({ timestampMicros: firstStartMicros + seconds(3_600) }))

  // Assert: groups 5 and 6 still cover the window and the outlier is not group 7's start
  expect(audio.covering(firstStartMicros, firstStartMicros + seconds(1.5))).toEqual({ start: 5n, end: 6n })
  const videoStarts = new Map([
    [5n, firstStartMicros],
    [6n, firstStartMicros + seconds(1)],
    [7n, firstStartMicros + seconds(2)]
  ])
  expect(audio.sharesVideoIds((groupId) => videoStarts.get(groupId))).toBe(true)
})

test('an audio group the publisher ended with End of Group is closed and covers a window while it is the newest', () => {
  // Arrange
  const audio = everyTwoSeconds()
  expect([audio.closedUntil(seconds(17)), audio.covering(seconds(16.5), seconds(20))]).toEqual([
    false,
    { start: 7n, end: 7n }
  ])

  // Act
  audio.endGroup(8n)

  // Assert
  expect(audio.closedUntil(seconds(17))).toBe(true)
  expect(audio.covering(seconds(16.5), seconds(20))).toEqual({ start: 8n, end: 8n })
})

test('a group TRACK_STATUS reports as the largest starts where the live audio has reached', () => {
  // Arrange
  const audio = new AudioGroups()
  const firstCaptureMicros = recordLive(audio, 5n)
  environment.advanceTo(environment.nowMs + 2_000)

  // Act
  audio.recordLiveGroup(6n)

  // Assert
  const startOfSix = firstCaptureMicros + seconds(2)
  expect(audio.newestGroupId).toBe(6n)
  expect([audio.closedUntil(startOfSix), audio.closedUntil(startOfSix + 1)]).toEqual([true, false])
  expect(audio.covering(firstCaptureMicros, startOfSix)).toEqual({ start: 5n, end: 5n })
})

test('a group TRACK_STATUS reports that is not newer than the newest audio group changes nothing', () => {
  // Arrange
  const audio = new AudioGroups()
  const firstCaptureMicros = recordLive(audio, 5n)
  environment.advanceTo(environment.nowMs + 2_000)
  recordLive(audio, 6n)
  environment.advanceTo(environment.nowMs + 10_000)

  // Act
  audio.recordLiveGroup(6n)
  audio.recordLiveGroup(4n)

  // Assert
  expect(audio.newestGroupId).toBe(6n)
  expect(audio.closedUntil(firstCaptureMicros + seconds(5))).toBe(false)
  expect(audio.covering(firstCaptureMicros, firstCaptureMicros + seconds(1))).toEqual({ start: 5n, end: 5n })
})
