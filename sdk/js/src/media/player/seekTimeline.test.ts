import { expect, test } from '@playwright/test'
import { seededRandom } from '../../testing/seededRandom'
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
  vodTracks,
  roomTrack,
  listedTimeline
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
  seek.followMediaTimeline(listedTimeline('audio_timeline', ['audio']))
  seek.applyCatalogTracks([{ name: 'audio', label: 'audio', isLive: true }])
  return seek
}

function locate(captureMs: number): LocHeader {
  return buildLocHeader({ timestampMicros: captureMs * MICROS_PER_MILLI })
}

test('a later catalog updates the tracks the followed timeline depends on', () => {
  // Arrange: the source's video is muted when the first catalog arrives
  const seek = new SeekTimeline()
  const first = seek.followMediaTimeline(listedTimeline('video_timeline', ['audio']))

  // Act
  const again = seek.followMediaTimeline(listedTimeline('video_timeline', ['video', 'audio']))
  const other = seek.followMediaTimeline(listedTimeline('screenshare_timeline', ['screenshare']))

  // Assert
  expect([first, again, other]).toEqual([true, false, false])
  expect(seek.mediaTimelineTrackName).toBe('video_timeline')
  expect(seek.stampedByMediaTimeline(roomTrack('video'))).toBe(true)
  expect(seek.stampedByMediaTimeline(roomTrack('screenshare'))).toBe(false)
})

test('the media timeline does not place the groups of the same name in another namespace', () => {
  // Arrange
  const seek = followingVideoTimeline()

  // Act
  seek.replaceMediaTimeline(timelineObject(100, 120), { name: 'video', namespace: 'room/screen' })

  // Assert
  expect(seek.groups.oldest).toBeUndefined()
})

test('a timeline whose SUBSCRIBE failed is followed again at the next catalog', () => {
  // Arrange
  const seek = new SeekTimeline()
  seek.followMediaTimeline(listedTimeline('video_timeline', ['video']))

  // Act
  seek.forgetMediaTimeline()
  const again = seek.followMediaTimeline(listedTimeline('video_timeline', ['video']))

  // Assert
  expect(again).toBe(true)
})

test('the groups of a finished broadcast stay listed while its timeline moves to another namespace', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.applyCatalogTracks(vodTracks(40_000))
  seek.replaceMediaTimeline(timelineObject(100, 120), roomTrack('video'))

  // Act
  const moved = seek.followMediaTimeline(listedTimeline('video_timeline', ['video'], 'room/camera'))

  // Assert
  expect(moved).toBe(true)
  expect(seek.axis().seekable).toBe(true)
})

test('a seek reaches a group only the media timeline lists', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), roomTrack('video'))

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
  seek.replaceMediaTimeline(timelineObject(100, 120), roomTrack('screenshare'))

  // Assert
  expect(seek.groups.latest).toBeUndefined()
  expect(seek.axis().seekable).toBe(false)
})

test('a group a FETCH found evicted stays forgotten while the timeline still lists it', () => {
  // Arrange
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), roomTrack('video'))
  seek.groups.forget(100n)
  seek.groups.forget(101n)

  // Act
  seek.replaceMediaTimeline(timelineObject(100, 121), roomTrack('video'))
  const beforeOldest = seek.groups.resolveSeekTarget(0)
  const next = seek.groups.resolveSeekTarget((FIRST_ENCODED_AT_MS + 2 * GROUP_MS) * MICROS_PER_MILLI)
  const evicted = seek.groups.resolveSeekTarget((FIRST_ENCODED_AT_MS + GROUP_MS) * MICROS_PER_MILLI)

  // Assert: forgotten groups stay out of the closed timeline, and a live seek
  // before its oldest retained group is unavailable
  expect(beforeOldest).toBeUndefined()
  expect(next?.groupId).toBe(102n)
  expect(evicted).toBeUndefined()
})

test('a timeline object replaces the groups the previous one listed', () => {
  // Arrange: groups 100 to 102 are listed at the base time
  const baseMs = FIRST_ENCODED_AT_MS + 10_000
  const oldEntries = [0, 1, 2].map((index): [number, number] => [100 + index, baseMs + index * GROUP_MS])
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineAt(oldEntries), roomTrack('video'))

  // Act: the publisher replaces them with groups 110 to 112 starting 10 s later
  const newStartMs = baseMs + 10_000
  const newEntries = [0, 1, 2].map((index): [number, number] => [110 + index, newStartMs + index * GROUP_MS])
  seek.replaceMediaTimeline(timelineAt(newEntries), roomTrack('video'))

  // Assert: the old groups and their capture times are unreachable
  expect(seek.groups.oldest?.groupId).toBe(110n)
  expect(seek.groups.latest?.groupId).toBe(112n)
  expect(seek.groups.startOf(100n)).toBeUndefined()
  expect(seek.groups.startOf(102n)).toBeUndefined()
  expect(seek.groups.resolveSeekTarget(baseMs * MICROS_PER_MILLI)).toBeUndefined()
  expect(seek.groups.resolveSeekTarget(newStartMs * MICROS_PER_MILLI)?.groupId).toBe(110n)
})

test('a group the publisher ended with End of Group is a closed seek target while it is the newest', () => {
  // Arrange: the newest listed group 102 is still open
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 102), roomTrack('video'))
  const inNewest = (FIRST_ENCODED_AT_MS + 2 * GROUP_MS + 500) * MICROS_PER_MILLI

  // Act: the publisher ends group 102
  const before = seek.groups.resolveSeekTarget(inNewest)
  seek.groups.endGroup(102n)

  // Assert: it becomes closed and reviewable, and the live seek boundary moves to the live edge
  expect(before?.groupId).toBe(101n)
  expect(seek.groups.newestClosed?.groupId).toBe(102n)
  expect(seek.groups.resolveSeekTarget(inNewest)?.groupId).toBe(102n)
  expect(seek.groups.liveSeekBoundaryMicros).toBe(seek.groups.liveEdgeMicros)
})

test('the audio of the source the timeline follows shares the video ids even when its groups start later', () => {
  // Arrange: the first audio of group 101 starts 800 ms after its video keyframe
  const seek = followingVideoTimeline()
  seek.replaceMediaTimeline(timelineObject(100, 120), roomTrack('video'))
  const audioStart: LocHeader = [
    { id: TIMESTAMP_ID, value: { varint: (FIRST_ENCODED_AT_MS + GROUP_MS + 800) * 1_000 } }
  ]
  seek.audio.record(101n, audioStart)

  // Act
  const sameSource = seek.audioSharesVideoIds(roomTrack('video'), roomTrack('audio'))
  const otherSource = seek.audioSharesVideoIds(roomTrack('screenshare'), roomTrack('audio'))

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
  seek.replaceMediaTimeline(JSON.stringify(records), roomTrack('video'))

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
  seek.replaceMediaTimeline(timelineObject(100, 109), roomTrack('video'))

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
  seek.replaceMediaTimeline(timelineObject(100, 109), roomTrack('video'))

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
  seek.replaceMediaTimeline(timelineAt(entries), roomTrack('audio'))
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

function audioTimelineAfterGap(): { seek: SeekTimeline; oldStartMs: number; newStartMs: number } {
  const oldStartMs = FIRST_ENCODED_AT_MS + 10_000
  const oldEntries = [0, 1, 2, 3, 4].map((index): [number, number] => [100 + index, oldStartMs + index * 1_000])
  const newStartMs = oldStartMs + 70_000
  const seek = audioOnlyTimeline()
  seek.replaceMediaTimeline(timelineAt(oldEntries), roomTrack('audio'))
  environment.advanceTo(oldStartMs + 4_000 + ARRIVAL_LAG_MS)
  seek.groups.record(104n, locate(oldStartMs + 4_000))
  environment.advanceTo(newStartMs + ARRIVAL_LAG_MS)
  seek.groups.record(105n, locate(newStartMs))
  environment.advanceTo(newStartMs + 1_000 + ARRIVAL_LAG_MS)
  seek.groups.record(106n, locate(newStartMs + 1_000))
  return { seek, oldStartMs, newStartMs }
}

test('a live timeline drops listed groups past the relay cache lifetime and seeks before its window are unavailable', () => {
  // Arrange: 70 s of silence between two audio bursts, the last media timeline still listing the first burst
  const { seek, oldStartMs, newStartMs } = audioTimelineAfterGap()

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
  expect(beforeTimeline).toBeUndefined()
  expect(retainedTarget?.groupId).toBe(105n)
  expect(emptyAxis.liveEdgeSeconds).toBeCloseTo((newStartMs + RETENTION_MS + 10_000 - ARRIVAL_LAG_MS) / 1_000, 6)
  expect(emptyAxis.replayableSeconds).toBe(0)
  expect(emptyAxis.seekable).toBe(false)
  expect(expiredTarget).toBeUndefined()
})

test('a live skip before the replayable window restarts from its oldest group while a seek there is unavailable', () => {
  // Arrange: an old burst aged out of the window and a newer burst is retained
  const { seek, newStartMs } = audioTimelineAfterGap()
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

test('clampToReplayableStart leaves a position alone for a broadcast that is not live', () => {
  // Arrange: a VOD timeline whose first group starts after the requested position
  const seek = followingVideoTimeline()
  seek.applyCatalogTracks(vodTracks(20_000))
  seek.replaceMediaTimeline(timelineObject(100, 109), roomTrack('video'))
  const beforeStart = FIRST_ENCODED_AT_MS * MICROS_PER_MILLI - 1

  // Act
  const clamped = seek.clampToReplayableStart(beforeStart)

  // Assert: VOD clamps inside resolveSeekTarget instead
  expect(clamped).toBe(beforeStart)
  expect(seek.groups.resolveSeekTarget(clamped)?.groupId).toBe(100n)
})

test('clampToReplayableStart leaves a position alone on an empty timeline', () => {
  // Arrange: a live timeline with no group retained
  const seek = audioOnlyTimeline()
  const position = 123_456_789

  // Act
  const clamped = seek.clampToReplayableStart(position)

  // Assert
  expect(clamped).toBe(position)
})

test('a live skip back in silence lands at the newest closed group while one before the newest group stays put', () => {
  // Arrange: two retained audio groups with 1 s between their starts
  const { seek, newStartMs } = audioTimelineAfterGap()
  const liveEdgeMicros = seek.groups.liveEdgeMicros ?? 0

  // Act
  const inSilence = seek.skipBackFromLiveMicros(liveEdgeMicros + 5_000 * MICROS_PER_MILLI)
  const insideNewestClosed = seek.skipBackFromLiveMicros((newStartMs + 500) * MICROS_PER_MILLI)
  const inOpenNewest = seek.skipBackFromLiveMicros((newStartMs + 1_000) * MICROS_PER_MILLI)

  // Assert
  expect(inSilence).toBe(newStartMs * MICROS_PER_MILLI)
  expect(insideNewestClosed).toBe((newStartMs + 500) * MICROS_PER_MILLI)
  expect(inOpenNewest).toBe(newStartMs * MICROS_PER_MILLI)
})

test('a live skip back inside an active open video group keeps its target instead of landing on the closed group', () => {
  // Arrange: two 30 s video groups, with the newest still receiving a frame 5 s before live
  const seek = followingVideoTimeline()
  const baseMs = FIRST_ENCODED_AT_MS + 10_000
  const deliver = (groupId: bigint, captureMs: number): void => {
    environment.advanceTo(captureMs + ARRIVAL_LAG_MS)
    seek.groups.record(groupId, locate(captureMs))
  }
  deliver(99n, baseMs - 10_000)
  deliver(100n, baseMs)
  deliver(101n, baseMs + 30_000)
  deliver(101n, baseMs + 38_000)
  const targetMicros = (baseMs + 33_000) * MICROS_PER_MILLI

  // Act: skip back 5 s from the live edge, still inside the open video group's received data
  const activeTarget = seek.skipBackFromLiveMicros(targetMicros)

  // Assert: the active open group keeps normal skip semantics rather than jumping to group 100
  expect(activeTarget).toBe(targetMicros)

  // Act: the open group goes idle for 10 s and the skip target falls past its last frame
  environment.advanceTo(baseMs + 48_000 + ARRIVAL_LAG_MS)
  const silentTarget = (seek.groups.liveEdgeMicros ?? 0) - 5_000 * MICROS_PER_MILLI

  // Assert: silence after the newest group lands at the newest closed group's start
  expect(seek.skipBackFromLiveMicros(silentTarget)).toBe(baseMs * MICROS_PER_MILLI)
})

test('a live skip back inside an active open audio-only group keeps its target instead of landing on the closed group', () => {
  // Arrange: two 30 s audio-only groups, with the newest receiving sound up to live
  const seek = audioOnlyTimeline()
  const baseMs = FIRST_ENCODED_AT_MS + 10_000
  const deliver = (groupId: bigint, captureMs: number): void => {
    environment.advanceTo(captureMs + ARRIVAL_LAG_MS)
    seek.groups.record(groupId, locate(captureMs))
  }
  deliver(99n, baseMs - 10_000)
  deliver(100n, baseMs)
  deliver(101n, baseMs + 30_000)
  deliver(101n, baseMs + 38_000)
  const targetMicros = (baseMs + 33_000) * MICROS_PER_MILLI

  // Act
  const activeTarget = seek.skipBackFromLiveMicros(targetMicros)

  // Assert: the active audio group keeps the target; after silence the closed group's start is used
  expect(activeTarget).toBe(targetMicros)
  environment.advanceTo(baseMs + 48_000 + ARRIVAL_LAG_MS)
  const silentTarget = (seek.groups.liveEdgeMicros ?? 0) - 5_000 * MICROS_PER_MILLI
  expect(seek.skipBackFromLiveMicros(silentTarget)).toBe(baseMs * MICROS_PER_MILLI)
})

test('a cached joining frame does not move the live edge backwards or resurrect listed groups', () => {
  // Arrange: a 70 s silent gap has aged out the first burst
  const { seek, oldStartMs, newStartMs } = audioTimelineAfterGap()
  const liveEdgeBefore = seek.groups.liveEdgeMicros

  // Act: a joining FETCH replays a frame captured 65 s before the live edge
  const cachedAtMs = newStartMs - 65_000
  seek.groups.record(200n, locate(cachedAtMs), true)
  const liveEdgeAfter = seek.groups.liveEdgeMicros
  const oldest = seek.groups.oldest

  // Assert: the cached frame is recorded as a mark but neither lag nor an old listed group comes back
  expect(liveEdgeBefore).toBeDefined()
  expect(liveEdgeAfter).toBe(liveEdgeBefore)
  expect(oldest?.groupId).toBe(105n)
  expect(seek.axis().liveEdgeSeconds).toBeCloseTo((newStartMs + 1_000) / 1_000, 6)
})

test('a live timeline keeps one retention horizon and a monotonic live edge as lag varies', () => {
  // Arrange: listed one-second audio groups, then live arrivals with varying lag
  const baseMs = FIRST_ENCODED_AT_MS + 100_000
  const listed = [0, 1, 2, 3, 4].map((index): [number, number] => [100 + index, baseMs + index * 1_000])
  const seek = audioOnlyTimeline()
  seek.replaceMediaTimeline(timelineAt(listed), roomTrack('audio'))
  environment.advanceTo(baseMs + 5_000 + ARRIVAL_LAG_MS)
  seek.groups.record(105n, locate(baseMs + 5_000))
  const random = seededRandom(0x5eed)
  const violations: string[] = []
  const forgotten = new Set<bigint>()
  const knownIds: bigint[] = [105n]
  let nextRecordId = 106n
  let nextListedId = 1_000_000n
  let nextBoundaryId = 2_000_000n
  let previousLiveEdge = Number.NEGATIVE_INFINITY
  let boundaryProbes = 0

  const check = (step: number): void => {
    const liveEdgeMicros = seek.groups.liveEdgeMicros
    if (liveEdgeMicros === undefined) {
      violations.push(`step ${step}: no live edge`)
      return
    }
    if (liveEdgeMicros < previousLiveEdge) {
      violations.push(`step ${step}: live edge moved backwards`)
    }
    previousLiveEdge = liveEdgeMicros
    const oldest = seek.groups.oldest
    const latest = seek.groups.latest
    if (oldest && latest && latest.captureMicros < oldest.captureMicros) {
      violations.push(`step ${step}: latest group is before oldest`)
    }
    if (oldest && oldest.captureMicros < liveEdgeMicros - RETENTION_MS * MICROS_PER_MILLI) {
      violations.push(`step ${step}: oldest group is past retention`)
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
    if (axis.seekable !== (seek.groups.newestClosed !== undefined && replayableMicros > 0)) {
      violations.push(`step ${step}: axis seekable disagrees`)
    }
    if (oldest) {
      const beforeOldest = seek.groups.resolveSeekTarget(oldest.captureMicros - 1)
      if (beforeOldest !== undefined) {
        violations.push(`step ${step}: a live seek before the oldest group resolved to ${beforeOldest.groupId}`)
      }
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
      if (forgotten.has(target.groupId)) {
        violations.push(`step ${step}: forgotten group ${target.groupId} resolved`)
      }
    } else if (seek.groups.newestClosed !== undefined && probe >= startMicros) {
      violations.push(`step ${step}: no target inside the replayable window`)
    }
  }

  // Act: random clock advances, arrivals with varying lag, timeline updates, forgetting and boundary probes
  for (let step = 0; step < 200; step += 1) {
    environment.advanceTo(environment.nowMs + Math.floor(random() * 3_000) + 1)
    const operation = random()
    if (operation < 0.25) {
      const lagMs = Math.floor(random() * 2_000) + 10
      const lateMs = random() < 0.25 ? Math.floor(random() * 5_000) : 0
      const cached = random() < 0.2
      seek.groups.record(nextRecordId, locate(Math.round(environment.nowMs - lagMs - lateMs)), cached)
      knownIds.push(nextRecordId)
      nextRecordId += 1n
    } else if (operation < 0.4) {
      seek.groups.recordLiveGroup(nextRecordId)
      knownIds.push(nextRecordId)
      nextRecordId += 1n
    } else if (operation < 0.65) {
      const lagMs = Math.floor(random() * 1_000) + 10
      const count = 1 + Math.floor(random() * 5)
      const startMs = Math.round(environment.nowMs - lagMs - Math.floor(random() * 4_000))
      const entries: [number, number][] = []
      for (let index = 0; index < count; index += 1) {
        entries.push([Number(nextListedId), startMs + index * 1_000])
        knownIds.push(nextListedId)
        nextListedId += 1n
      }
      seek.replaceMediaTimeline(timelineAt(entries), roomTrack('audio'))
    } else if (operation < 0.8 && knownIds.length > 0) {
      const forgottenId = knownIds[Math.floor(random() * knownIds.length)]!
      seek.groups.forget(forgottenId)
      forgotten.add(forgottenId)
    }
    if (step > 0 && step % 25 === 0) {
      const liveEdgeMicros = seek.groups.liveEdgeMicros
      if (liveEdgeMicros !== undefined && liveEdgeMicros % MICROS_PER_MILLI === 0) {
        const edgeMs = liveEdgeMicros / MICROS_PER_MILLI
        const listedBoundary = [
          [nextBoundaryId, edgeMs - RETENTION_MS + 1],
          [nextBoundaryId + 1n, edgeMs - RETENTION_MS],
          [nextBoundaryId + 2n, edgeMs - RETENTION_MS - 1]
        ] as [bigint, number][]
        nextBoundaryId += 3n
        seek.replaceMediaTimeline(timelineAt(listedBoundary.map(([id, ms]) => [Number(id), ms])), roomTrack('audio'))
        const markBoundary = listedBoundary.map(([id, ms]) => [id + 10n, ms] as [bigint, number])
        for (const [id, ms] of markBoundary) {
          seek.groups.record(id, locate(ms), true)
        }
        for (const [id, ms] of [...listedBoundary, ...markBoundary]) {
          const present = seek.groups.startOf(id) !== undefined
          const retained = ms >= edgeMs - RETENTION_MS
          if (present !== retained) {
            const ageMs = edgeMs - ms
            violations.push(`step ${step}: group at age ${ageMs} ms is ${present ? 'retained' : 'missing'}`)
          }
        }
        const [expiredId, expiredMs] = listedBoundary[2]!
        seek.replaceMediaTimeline(timelineAt([[Number(expiredId), expiredMs]]), roomTrack('audio'))
        if (seek.groups.startOf(expiredId) !== undefined) {
          violations.push(`step ${step}: an expired listed group returned`)
        }
        boundaryProbes += 1
      }
    }
    check(step)
  }

  // Assert
  expect(boundaryProbes).toBeGreaterThan(0)
  expect(violations).toEqual([])
})

test('a far-future capture timestamp does not skew the live edge or poison the timeline', () => {
  // Arrange: live audio groups with 300 ms of arrival lag
  const seek = audioOnlyTimeline()
  const baseMs = FIRST_ENCODED_AT_MS + 100_000
  const deliver = (groupId: bigint, captureMs: number): void => {
    environment.advanceTo(captureMs + ARRIVAL_LAG_MS)
    seek.groups.record(groupId, locate(captureMs))
  }
  deliver(100n, baseMs)
  deliver(101n, baseMs + 1_000)
  deliver(102n, baseMs + 2_000)

  // Act: one group arrives with a timestamp an hour ahead of the wall clock
  environment.advanceTo(baseMs + 3_000 + ARRIVAL_LAG_MS)
  const outlierCaptureMs = environment.nowMs + 3_600_000
  seek.groups.record(103n, locate(outlierCaptureMs))
  const liveEdgeAfterOutlier = seek.groups.liveEdgeMicros
  const beforeNextGroup = seek.groups.resolveSeekTarget((baseMs + 1_500) * MICROS_PER_MILLI)

  // Assert: the outlier is not a mark, the live edge stays on the wall clock and rewind is available
  expect(liveEdgeAfterOutlier).toBeCloseTo((baseMs + 3_000) * MICROS_PER_MILLI, 0)
  expect(seek.groups.startOf(103n)).toBeUndefined()
  expect(beforeNextGroup?.groupId).toBe(101n)
  expect(seek.axis().seekable).toBe(true)

  // Act / Assert: the next normal group is accepted again
  deliver(104n, baseMs + 4_000)
  expect(seek.groups.liveEdgeMicros).toBeCloseTo((baseMs + 4_000) * MICROS_PER_MILLI, 0)
  expect(seek.groups.startOf(104n)).toBeDefined()
})

test('a publisher clock stepping back by 60 s re-baselines the live edge and restores rewind', () => {
  // Arrange: live audio groups, then the publisher clock steps back 60 s
  const seek = audioOnlyTimeline()
  const baseMs = FIRST_ENCODED_AT_MS + 100_000
  environment.advanceTo(baseMs + ARRIVAL_LAG_MS)
  seek.groups.record(100n, locate(baseMs))
  for (let second = 1; second <= 3; second += 1) {
    environment.advanceTo(baseMs + second * 1_000 + ARRIVAL_LAG_MS)
    seek.groups.record(BigInt(100 + second), locate(baseMs + second * 1_000))
  }
  const stepBackMs = 60_000
  const stepAtMs = baseMs + 4_000

  // Act: groups keep arriving for 6 s on the clock that stepped back
  for (let elapsedMs = 0; elapsedMs <= 6_000; elapsedMs += 1_000) {
    environment.advanceTo(stepAtMs + elapsedMs + ARRIVAL_LAG_MS)
    const captureMs = environment.nowMs - ARRIVAL_LAG_MS - stepBackMs
    seek.groups.record(BigInt(200 + elapsedMs / 1_000), locate(captureMs))
  }

  // Assert: the live edge follows the new capture clock, old future marks are gone and rewind works
  const expectedEdgeMicros = (stepAtMs + 6_000 - stepBackMs) * MICROS_PER_MILLI
  expect(seek.groups.liveEdgeMicros).toBe(expectedEdgeMicros)
  expect(seek.groups.oldest?.groupId).toBe(205n)
  expect(seek.groups.latest?.groupId).toBe(206n)
  expect(seek.axis().seekable).toBe(true)
  expect(seek.groups.resolveSeekTarget(expectedEdgeMicros - 500 * MICROS_PER_MILLI)?.groupId).toBe(205n)
})

test('seeded clock steps, jitter and back-to-back outliers recover the live edge and rewind within a bounded time', () => {
  // Arrange: live audio arrivals once per second with jitter under 10 s for each seed, including a seven-tick plateau near the limit
  const RECOVERY_BOUND_MS = 10_000
  const JITTER_MAX_MS = 9_900
  const TICKS = 190
  const seeds = [0x5c10c, 0x3a7f1, 0xc0ffee]
  const violations: string[] = []
  let steps = 0
  let outliers = 0
  let backToBackOutliers = 0
  let jitterOnlyTicks = 0
  let recoveredChecks = 0

  for (const seed of seeds) {
    const seek = audioOnlyTimeline()
    const random = seededRandom(seed)
    let nowMs = FIRST_ENCODED_AT_MS + 100_000
    let clockOffsetMs = 0
    let nextGroupId = 100n
    const jitterMs = Array.from({ length: TICKS }, (_, tick) => {
      if (tick === 0) {
        return 0
      }
      if (tick <= 7) {
        return JITTER_MAX_MS
      }
      return Math.floor(random() * (JITTER_MAX_MS + 1))
    })
    const stepByTick = new Map<number, number>()
    for (const windowStart of [24, 64, 124]) {
      const tick = windowStart + Math.floor(random() * 3)
      const magnitudeMs = 20_000 + Math.floor(random() * 140_000)
      stepByTick.set(tick, random() < 0.5 ? magnitudeMs : -magnitudeMs)
    }
    const outlierByTick = new Map<number, number>()
    for (const base of [10, 84, 144]) {
      const tick = base + Math.floor(random() * 2)
      const magnitudeMs = 60_000 + Math.floor(random() * 3_540_000)
      outlierByTick.set(tick, random() < 0.5 ? magnitudeMs : -magnitudeMs)
    }
    for (const base of [44, 104, 164]) {
      const start = base + Math.floor(random() * 2)
      const length = 2 + Math.floor(random() * 2)
      const magnitudeMs = 60_000 + Math.floor(random() * 3_540_000)
      const offsetMs = random() < 0.5 ? magnitudeMs : -magnitudeMs
      for (let offset = 0; offset < length; offset += 1) {
        outlierByTick.set(start + offset, offsetMs)
      }
      backToBackOutliers += 1
    }
    let expectedLagMs: number | undefined
    let pendingStep: { confirmTick: number; minLagMs: number; dropsEdge: boolean } | undefined
    let previousEdgeMicros = Number.NEGATIVE_INFINITY
    let lastEventMs = nowMs

    // Act: inject seeded clock steps, single outliers and back-to-back outliers with jitter
    for (let tick = 0; tick < TICKS; tick += 1) {
      nowMs += 1_000
      environment.advanceTo(nowMs)
      const stepDeltaMs = stepByTick.get(tick)
      if (stepDeltaMs !== undefined) {
        clockOffsetMs += stepDeltaMs
        steps += 1
        lastEventMs = nowMs
      }
      const outlierOffsetMs = outlierByTick.get(tick) ?? 0
      if (outlierOffsetMs !== 0) {
        outliers += 1
        lastEventMs = nowMs
      }
      const jitter = jitterMs[tick]!
      const captureMs = nowMs - ARRIVAL_LAG_MS - jitter + clockOffsetMs + outlierOffsetMs
      seek.groups.record(nextGroupId, locate(captureMs))
      nextGroupId += 1n
      const observedLagMs = ARRIVAL_LAG_MS + jitter - clockOffsetMs - outlierOffsetMs
      let pendingThisTick = false
      let jitterOnlyThisTick = false
      let allowBackward = false
      if (stepDeltaMs !== undefined) {
        pendingThisTick = true
        pendingStep = { confirmTick: tick + 5, minLagMs: observedLagMs, dropsEdge: stepDeltaMs < 0 }
      } else if (pendingStep && tick === pendingStep.confirmTick) {
        pendingStep.minLagMs = Math.min(pendingStep.minLagMs, observedLagMs)
        expectedLagMs = pendingStep.minLagMs
        allowBackward = pendingStep.dropsEdge
        pendingStep = undefined
      } else if (pendingStep) {
        pendingThisTick = true
        pendingStep.minLagMs = Math.min(pendingStep.minLagMs, observedLagMs)
      } else if (outlierOffsetMs !== 0) {
        pendingThisTick = true
      } else {
        jitterOnlyThisTick = true
        jitterOnlyTicks += 1
        expectedLagMs = expectedLagMs === undefined ? observedLagMs : Math.min(expectedLagMs, observedLagMs)
      }

      const liveEdgeMicros = seek.groups.liveEdgeMicros
      if (expectedLagMs === undefined || liveEdgeMicros === undefined) {
        violations.push(`seed ${seed.toString(16)} tick ${tick}: no live edge`)
        continue
      }
      const expectedEdgeMicros = (nowMs - expectedLagMs) * MICROS_PER_MILLI
      if (liveEdgeMicros !== expectedEdgeMicros) {
        const cause = jitterOnlyThisTick
          ? 'jitter re-baselined the live edge'
          : 'live edge disagrees with the expected lag'
        violations.push(
          `seed ${seed.toString(16)} tick ${tick}: ${cause}: ${liveEdgeMicros} is not ${expectedEdgeMicros} (lag ${expectedLagMs} ms)`
        )
      }
      if (pendingThisTick && liveEdgeMicros < previousEdgeMicros) {
        violations.push(`seed ${seed.toString(16)} tick ${tick}: live edge moved backwards while a shift was pending`)
      }
      if (!allowBackward && liveEdgeMicros < previousEdgeMicros) {
        violations.push(`seed ${seed.toString(16)} tick ${tick}: live edge moved backwards`)
      }
      previousEdgeMicros = liveEdgeMicros
      if (nowMs - lastEventMs >= RECOVERY_BOUND_MS) {
        const axis = seek.axis()
        if (!axis.seekable) {
          violations.push(`seed ${seed.toString(16)} tick ${tick}: rewind is unavailable`)
        }
        const target = seek.groups.resolveSeekTarget(expectedEdgeMicros - 2_000 * MICROS_PER_MILLI)
        if (target === undefined) {
          violations.push(`seed ${seed.toString(16)} tick ${tick}: no replay target two seconds behind live`)
        }
        recoveredChecks += 1
      }
    }
  }

  // Assert
  expect(steps).toBeGreaterThan(0)
  expect(outliers).toBeGreaterThan(0)
  expect(backToBackOutliers).toBeGreaterThan(0)
  expect(jitterOnlyTicks).toBeGreaterThan(0)
  expect(recoveredChecks).toBeGreaterThan(0)
  expect(violations).toEqual([])
})
