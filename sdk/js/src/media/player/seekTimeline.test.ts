import { expect, test } from '@playwright/test'
import { buildLocHeader } from '../internal/testing/locHeader'
import { type LocHeader, TIMESTAMP_ID } from '../internal/loc'
import { SeekTimeline } from './seekTimeline'
import { FakeMediaEnvironment } from './testing/fakeMediaEnvironment'
import {
  FIRST_ENCODED_AT_MS,
  GROUP_MS,
  followingVideoTimeline,
  timeline,
  timelineAt,
  timelineObject,
  vodTracks
} from './testing/mediaTimelineFixtures'

const MICROS_PER_MILLI = 1_000
const RETENTION_MS = 60_000
const ARRIVAL_LAG_MS = 300

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function audioOnlyTimeline(): SeekTimeline {
  const seek = new SeekTimeline()
  seek.followMediaTimeline(timeline('audio_timeline', ['audio']))
  seek.applyCatalogTracks([{ name: 'audio', label: 'audio', isLive: true }])
  return seek
}

function locate(captureMs: number): LocHeader {
  return buildLocHeader({ timestampMicros: captureMs * MICROS_PER_MILLI })
}

test('a later catalog updates the tracks the followed timeline depends on', () => {
  // Arrange: the source's video is muted when the first catalog arrives
  const seek = new SeekTimeline()
  const first = seek.followMediaTimeline(timeline('video_timeline', ['audio']))

  // Act
  const again = seek.followMediaTimeline(timeline('video_timeline', ['video', 'audio']))
  const other = seek.followMediaTimeline(timeline('screenshare_timeline', ['screenshare']))

  // Assert
  expect([first, again, other]).toEqual([true, false, false])
  expect(seek.mediaTimelineTrackName).toBe('video_timeline')
  expect(seek.stampedByMediaTimeline('video')).toBe(true)
  expect(seek.stampedByMediaTimeline('screenshare')).toBe(false)
})

test('a timeline whose SUBSCRIBE failed is followed again at the next catalog', () => {
  // Arrange
  const seek = new SeekTimeline()
  seek.followMediaTimeline(timeline('video_timeline', ['video']))

  // Act
  seek.forgetMediaTimeline()
  const again = seek.followMediaTimeline(timeline('video_timeline', ['video']))

  // Assert
  expect(again).toBe(true)
})

test('a seek reaches a group only the media timeline lists', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), 'video')

  // Act
  const target = seek.groups.resolveSeekTarget((FIRST_ENCODED_AT_MS + 5 * GROUP_MS + 500) * 1_000)

  // Assert: group 120 is still open
  expect(target?.groupId).toBe(105n)
  expect(seek.groups.newestClosed?.groupId).toBe(119n)
  expect(seek.axis().replayableSeconds).toBe(40)
})

test('the groups of another source are no seek targets', () => {
  // Arrange
  const seek = followingVideoTimeline()

  // Act
  seek.replaceMediaTimeline(timelineObject(100, 120), 'screenshare')

  // Assert
  expect(seek.groups.latest).toBeUndefined()
  expect(seek.axis().seekable).toBe(false)
})

test('a group a FETCH found evicted stays forgotten while the timeline still lists it', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), 'video')
  seek.groups.forget(100n)
  seek.groups.forget(101n)

  // Act
  seek.replaceMediaTimeline(timelineObject(100, 121), 'video')
  const first = seek.groups.resolveSeekTarget(0)
  const next = seek.groups.resolveSeekTarget((FIRST_ENCODED_AT_MS + 2 * GROUP_MS) * MICROS_PER_MILLI)
  const evicted = seek.groups.resolveSeekTarget((FIRST_ENCODED_AT_MS + GROUP_MS) * MICROS_PER_MILLI)

  // Assert: forgotten groups stay out of the closed timeline, a position
  // inside the aged-out part is outside the window, and a position before the
  // timeline's first group starts from its oldest group
  expect(first?.groupId).toBe(102n)
  expect(next?.groupId).toBe(102n)
  expect(evicted).toBeUndefined()
})

test('a timeline object replaces the groups the previous one listed', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), 'video')

  // Act: the publisher no longer keeps groups 100 to 109
  seek.replaceMediaTimeline(timelineObject(110, 130), 'video')

  // Assert
  expect(seek.groups.oldest?.groupId).toBe(110n)
  expect(seek.groups.resolveSeekTarget(FIRST_ENCODED_AT_MS * MICROS_PER_MILLI)?.groupId).toBe(110n)
  expect(seek.groups.latest?.groupId).toBe(130n)
})

test('the audio of the source the timeline follows shares the video ids even when its groups start later', () => {
  // Arrange: the first audio of group 101 starts 800 ms after its video keyframe
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), 'video')
  const audioStart: LocHeader = [
    { id: TIMESTAMP_ID, value: { varint: (FIRST_ENCODED_AT_MS + GROUP_MS + 800) * 1_000 } }
  ]
  seek.audio.record(101n, audioStart)

  // Act
  const sameSource = seek.audioSharesVideoIds('video', 'audio')
  const otherSource = seek.audioSharesVideoIds('screenshare', 'audio')

  // Assert
  expect([sameSource, otherSource]).toEqual([true, false])
})

test('a live axis is the replayable window, whatever presentation times the timeline lists', () => {
  // Arrange: groups 100 to 110 start every 2 s, with presentation times from 60 s
  const seek = followingVideoTimeline()
  const records = Array.from({ length: 11 }, (_, index) => [
    60_000 + index * GROUP_MS,
    [100 + index, 0],
    FIRST_ENCODED_AT_MS + index * GROUP_MS
  ])

  // Act
  seek.replaceMediaTimeline(JSON.stringify(records), 'video')

  // Assert
  const liveEdgeSeconds = (FIRST_ENCODED_AT_MS + 10 * GROUP_MS) / 1_000
  expect(seek.axis()).toEqual({
    liveEdgeSeconds,
    replayableStartSeconds: liveEdgeSeconds - 20,
    broadcastStartSeconds: undefined,
    replayableSeconds: 20,
    seekable: true
  })
})

test('the axis of a broadcast that is not live runs from the first timeline record for its duration', () => {
  // Arrange: groups 100 to 109 start every 2 s, and the last one lasts 2 s
  const seek = followingVideoTimeline()
  seek.applyCatalogTracks(vodTracks(20_000))

  // Act
  seek.replaceMediaTimeline(timelineObject(100, 109), 'video')

  // Assert
  const startSeconds = FIRST_ENCODED_AT_MS / 1_000
  expect(seek.live).toBe(false)
  expect(seek.axis()).toEqual({
    liveEdgeSeconds: startSeconds + 20,
    replayableStartSeconds: startSeconds,
    broadcastStartSeconds: startSeconds,
    replayableSeconds: 20,
    seekable: true
  })
})

test('the newest group of a broadcast that is not live is closed and a seek target', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.applyCatalogTracks(vodTracks(20_000))
  seek.replaceMediaTimeline(timelineObject(100, 109), 'video')

  // Act
  const target = seek.groups.resolveSeekTarget((FIRST_ENCODED_AT_MS + 30_000) * 1_000)

  // Assert
  expect(target?.groupId).toBe(109n)
  expect(seek.groups.newestClosed?.groupId).toBe(109n)
})

test('a broadcast with a track that is live, or that does not say, stays live', () => {
  // Arrange
  const seek = new SeekTimeline()
  const [video, audio] = vodTracks(20_000)

  // Act
  seek.applyCatalogTracks([video, { ...audio, isLive: true }])
  const withLiveAudio = seek.live
  seek.applyCatalogTracks([video, { name: 'audio', label: 'audio' }])
  const withGivenAudio = seek.live

  // Assert
  expect([withLiveAudio, withGivenAudio]).toEqual([true, true])
})

test('the live edge advances through a silent publisher while the window keeps its oldest group', () => {
  // Arrange: five 1 s audio groups end 16 s ago, and the publisher's capture lag is 300 ms
  const firstCaptureMs = FIRST_ENCODED_AT_MS + 10_000
  const entries = [0, 1, 2, 3, 4].map((index): [number, number] => [100 + index, firstCaptureMs + index * 1_000])
  const seek = audioOnlyTimeline()
  seek.replaceMediaTimeline(timelineAt(entries), 'audio')
  environment.advanceTo(firstCaptureMs + 4_000 + ARRIVAL_LAG_MS)
  seek.groups.record(104n, locate(firstCaptureMs + 4_000))
  environment.advanceTo(firstCaptureMs + 4_000 + ARRIVAL_LAG_MS + 16_000)

  // Act
  const axis = seek.axis()
  const behind = seek.groups.secondsBehindLive(102n)

  // Assert: the live edge follows the wall clock, and the replayable window still starts at the oldest group
  expect(axis.liveEdgeSeconds).toBeCloseTo((firstCaptureMs + 4_000 + 16_000) / 1_000, 6)
  expect(axis.replayableStartSeconds).toBeCloseTo(firstCaptureMs / 1_000, 6)
  expect(axis.replayableSeconds).toBeCloseTo(20, 6)
  expect(axis.seekable).toBe(true)
  expect(behind).toBeCloseTo(18, 6)
})

test('a live timeline drops listed groups past the relay cache lifetime and seeks before its window are unavailable', () => {
  // Arrange: 70 s of silence between two audio bursts, the last media timeline still listing the first burst
  const oldStartMs = FIRST_ENCODED_AT_MS + 10_000
  const oldEntries = [0, 1, 2, 3, 4].map((index): [number, number] => [100 + index, oldStartMs + index * 1_000])
  const newStartMs = oldStartMs + 70_000
  const seek = audioOnlyTimeline()
  seek.replaceMediaTimeline(timelineAt(oldEntries), 'audio')
  environment.advanceTo(oldStartMs + 4_000 + ARRIVAL_LAG_MS)
  seek.groups.record(104n, locate(oldStartMs + 4_000))
  environment.advanceTo(newStartMs + ARRIVAL_LAG_MS)
  seek.groups.record(105n, locate(newStartMs))
  environment.advanceTo(newStartMs + 1_000 + ARRIVAL_LAG_MS)
  seek.groups.record(106n, locate(newStartMs + 1_000))

  // Act
  const oldest = seek.groups.oldest
  const axis = seek.axis()
  const oldTarget = seek.groups.resolveSeekTarget((oldStartMs + 2_000) * MICROS_PER_MILLI)
  const beforeTimeline = seek.groups.resolveSeekTarget(oldStartMs * MICROS_PER_MILLI - 1)
  const retainedTarget = seek.groups.resolveSeekTarget(newStartMs * MICROS_PER_MILLI)
  environment.advanceTo(newStartMs + RETENTION_MS + 10_000)
  const emptyAxis = seek.axis()
  const expiredTarget = seek.groups.resolveSeekTarget(newStartMs * MICROS_PER_MILLI)

  // Assert: the old burst is gone from the window and targets; the empty window still reports the wall-clock live edge
  expect(oldest?.groupId).toBe(105n)
  expect(axis.replayableStartSeconds).toBeCloseTo(newStartMs / 1_000, 6)
  expect(axis.liveEdgeSeconds).toBeCloseTo((newStartMs + 1_000) / 1_000, 6)
  expect(axis.replayableSeconds).toBeCloseTo(1, 6)
  expect(axis.seekable).toBe(true)
  expect(oldTarget).toBeUndefined()
  expect(beforeTimeline?.groupId).toBe(105n)
  expect(retainedTarget?.groupId).toBe(105n)
  expect(emptyAxis.liveEdgeSeconds).toBeCloseTo((newStartMs + RETENTION_MS + 10_000 - ARRIVAL_LAG_MS) / 1_000, 6)
  expect(emptyAxis.replayableSeconds).toBe(0)
  expect(emptyAxis.seekable).toBe(false)
  expect(expiredTarget).toBeUndefined()
})

test('a live skip before the replayable window restarts from its oldest group while a seek there is unavailable', () => {
  // Arrange: an old burst aged out of the window and a newer burst is retained
  const oldStartMs = FIRST_ENCODED_AT_MS + 10_000
  const oldEntries = [0, 1, 2, 3, 4].map((index): [number, number] => [100 + index, oldStartMs + index * 1_000])
  const newStartMs = oldStartMs + 70_000
  const seek = audioOnlyTimeline()
  seek.replaceMediaTimeline(timelineAt(oldEntries), 'audio')
  environment.advanceTo(oldStartMs + 4_000 + ARRIVAL_LAG_MS)
  seek.groups.record(104n, locate(oldStartMs + 4_000))
  environment.advanceTo(newStartMs + ARRIVAL_LAG_MS)
  seek.groups.record(105n, locate(newStartMs))
  environment.advanceTo(newStartMs + 1_000 + ARRIVAL_LAG_MS)
  seek.groups.record(106n, locate(newStartMs + 1_000))
  const oldest = seek.groups.oldest
  const beforeWindow = (newStartMs - 1_000) * MICROS_PER_MILLI

  // Act: a seek lands in the aged-out part, while a skip clamp starts at the oldest retained group
  const sought = seek.groups.resolveSeekTarget(beforeWindow)
  const clamped = seek.clampToReplayableStart(beforeWindow)
  const skipped = seek.groups.resolveSeekTarget(clamped)

  // Assert
  expect(oldest?.groupId).toBe(105n)
  expect(sought).toBeUndefined()
  expect(clamped).toBe(oldest?.captureMicros)
  expect(skipped?.groupId).toBe(105n)
})

function seededRandom(seed: number): () => number {
  let state = seed >>> 0
  return () => {
    state = (state + 0x6d2b79f5) >>> 0
    let value = Math.imul(state ^ (state >>> 15), 1 | state)
    value = (value + Math.imul(value ^ (value >>> 7), 61 | value)) ^ value
    return ((value ^ (value >>> 14)) >>> 0) / 4_294_967_296
  }
}

test('a live timeline keeps its window and seek targets within the retention horizon as time advances', () => {
  // Arrange: one-second audio groups listed first, then live groups arriving with a fixed capture lag
  const baseMs = FIRST_ENCODED_AT_MS + 100_000
  const listed = [0, 1, 2, 3, 4].map((index): [number, number] => [100 + index, baseMs + index * 1_000])
  const seek = audioOnlyTimeline()
  seek.replaceMediaTimeline(timelineAt(listed), 'audio')
  environment.advanceTo(baseMs + 5_000 + ARRIVAL_LAG_MS)
  seek.groups.record(105n, locate(baseMs + 5_000))
  const random = seededRandom(0x5eed)
  const violations: string[] = []
  let nextGroupId = 106n
  let previousLiveEdge = Number.NEGATIVE_INFINITY
  let previousOldest = Number.NEGATIVE_INFINITY

  // Act / Assert: random clock advances and live group arrivals never break the window or target invariants
  for (let step = 0; step < 200; step += 1) {
    environment.advanceTo(environment.nowMs + Math.floor(random() * 3_000) + 1)
    if (random() < 0.15) {
      seek.groups.record(nextGroupId, locate(environment.nowMs - ARRIVAL_LAG_MS))
      nextGroupId += 1n
    }
    const liveEdgeMicros = seek.groups.liveEdgeMicros
    if (liveEdgeMicros === undefined) {
      violations.push(`step ${step}: no live edge`)
      continue
    }
    if (Math.abs(liveEdgeMicros - (environment.nowMs - ARRIVAL_LAG_MS) * MICROS_PER_MILLI) > 0.001) {
      violations.push(`step ${step}: live edge does not follow the wall clock`)
    }
    if (liveEdgeMicros < previousLiveEdge) {
      violations.push(`step ${step}: live edge moved backwards`)
    }
    previousLiveEdge = liveEdgeMicros
    const oldest = seek.groups.oldest
    if (oldest) {
      if (oldest.captureMicros < previousOldest) {
        violations.push(`step ${step}: oldest group moved backwards`)
      }
      previousOldest = oldest.captureMicros
      if (oldest.captureMicros < liveEdgeMicros - RETENTION_MS * MICROS_PER_MILLI) {
        violations.push(`step ${step}: oldest group is past retention`)
      }
    }
    const axis = seek.axis()
    const startMicros = oldest?.captureMicros ?? liveEdgeMicros
    const replayableMicros = Math.max(0, liveEdgeMicros - startMicros)
    if (Math.abs(axis.liveEdgeSeconds * 1_000_000 - liveEdgeMicros) > 0.001) {
      violations.push(`step ${step}: axis live edge disagrees`)
    }
    if (Math.abs(axis.replayableStartSeconds * 1_000_000 - startMicros) > 0.001) {
      violations.push(`step ${step}: axis replay start disagrees`)
    }
    if (Math.abs(axis.replayableSeconds * 1_000_000 - replayableMicros) > 0.001) {
      violations.push(`step ${step}: axis replayable length disagrees`)
    }
    const probe = startMicros + Math.floor(random() * (replayableMicros + 1))
    const target = seek.groups.resolveSeekTarget(probe)
    if (target) {
      if (target.captureMicros > probe) {
        violations.push(`step ${step}: target is after the request`)
      }
      if (target.captureMicros < liveEdgeMicros - RETENTION_MS * MICROS_PER_MILLI) {
        violations.push(`step ${step}: target is past retention`)
      }
    } else if (seek.groups.newestClosed !== undefined) {
      violations.push(`step ${step}: no target inside the replayable window`)
    }
    if (oldest) {
      const beforeWindow = oldest.captureMicros - 1
      const beforeTarget = seek.groups.resolveSeekTarget(beforeWindow)
      if (beforeWindow >= baseMs * MICROS_PER_MILLI) {
        if (beforeTarget !== undefined) {
          violations.push(`step ${step}: a live seek inside the aged-out window resolved to a group`)
        }
      } else if (seek.groups.newestClosed !== undefined && beforeTarget?.groupId !== oldest.groupId) {
        violations.push(
          `step ${step}: a live seek before the timeline's first group did not start from the oldest group`
        )
      }
    }
  }

  // Assert
  expect(violations).toEqual([])
})
