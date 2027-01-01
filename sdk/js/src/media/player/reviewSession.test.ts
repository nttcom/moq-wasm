import { expect, test } from '@playwright/test'
import type { MediaCatalogTrack } from '../catalog'
import { ReviewGroupStore } from './reviewGroupStore'
import {
  type ReviewHost,
  ReviewSession,
  type ReviewWindow,
  type ReviewWindowResult,
  reviewWindowBytes,
  steppedFrameMicros
} from './reviewSession'
import { StreamResetError } from '../../core/session'
import { settle } from '../../testing/settle'
import { FakeSession, receivedObject } from './testing/fakeSession'
import {
  followingVideoTimeline,
  GROUP_MS,
  groupStartMicros,
  timelineAt,
  timelineObject,
  vodTracks,
  roomTrack,
  listedTimeline
} from './testing/mediaTimelineFixtures'
import { RequestError, RequestErrorCode } from '../../core/requestError'
import { monotonicUnixMicros } from '../internal/clock'
import { SeekTimeline } from './seekTimeline'
import { TrackSubscriptions } from './trackSubscriptions'

const FIRST_GROUP = 100
const LAST_GROUP = 109

function recordingHost(tracks: MediaCatalogTrack[], paused = false) {
  const played: bigint[] = []
  const windows: ReviewWindow[] = []
  const seeks: number[] = []
  const failures: string[] = []
  const calls = { windowsEnded: 0 }
  const caughtUp: (number | undefined)[] = []
  let resolveEnded: (throughMicros: number | undefined) => void = () => {}
  const ended = new Promise<number | undefined>((resolve) => {
    resolveEnded = resolve
  })
  const host: ReviewHost = {
    playedTrack: (kind) => {
      const track = tracks.find(({ name }) => name === kind)
      return track && { name: track.name, track }
    },
    playWindow: (window) => {
      played.push(window.start)
      windows.push(window)
      return paused ? new Promise(() => {}) : Promise.resolve(true)
    },
    reachedEnd: (_session, throughMicros) => resolveEnded(throughMicros),
    caughtUp: async (_session, throughMicros) => {
      caughtUp.push(throughMicros)
    },
    windowStarted: () => {},
    windowsEnded: () => {
      calls.windowsEnded += 1
    },
    paused: () => paused,
    fastForwardDrained: () => false,
    observeLiveGroup: () => {},
    resumeLiveForward: () => {},
    goLive: () => {},
    seek: (captureMicros) => seeks.push(captureMicros),
    failed: (description) => failures.push(description)
  }
  return { host, played, windows, seeks, failures, ended, calls, caughtUp }
}

function vodObjects(withoutVideo: number[] = [], withoutAudio: number[] = []) {
  const objects = (without: number[]) => {
    const kept = []
    for (let groupId = FIRST_GROUP; groupId <= LAST_GROUP; groupId += 1) {
      if (!without.includes(groupId)) {
        kept.push(receivedObject(BigInt(groupId), 0n, groupStartMicros(FIRST_GROUP, groupId)))
      }
    }
    return kept
  }
  return { video: objects(withoutVideo), audio: objects(withoutAudio) }
}

function vodTimeline(tracks: MediaCatalogTrack[] = []): SeekTimeline {
  const timeline = followingVideoTimeline()
  if (tracks.length > 0) {
    timeline.applyCatalogTracks(tracks)
  }
  timeline.replaceMediaTimeline(timelineObject(FIRST_GROUP, LAST_GROUP), roomTrack('video'))
  return timeline
}

function audioOnlyTimeline(tracks: MediaCatalogTrack[] = []): SeekTimeline {
  const timeline = new SeekTimeline()
  timeline.followMediaTimeline(listedTimeline('audio_timeline', ['audio']))
  if (tracks.length > 0) {
    timeline.applyCatalogTracks(tracks)
  }
  timeline.replaceMediaTimeline(timelineObject(FIRST_GROUP, LAST_GROUP), roomTrack('audio'))
  return timeline
}

function groupStore(): ReviewGroupStore<ReviewWindowResult> {
  return new ReviewGroupStore(reviewWindowBytes)
}

function reviewOf(
  groupId: number,
  session: FakeSession,
  timeline: SeekTimeline,
  host: ReviewHost,
  groups: ReviewGroupStore<ReviewWindowResult>,
  subscriptions = new TrackSubscriptions(session.context(), () => {}),
  captureMicros = groupStartMicros(FIRST_GROUP, groupId)
): ReviewSession {
  const target = timeline.groups.resolveSeekTarget(captureMicros)
  if (!target) {
    throw new Error('the timeline lists no group')
  }
  return new ReviewSession(session.context(), timeline, subscriptions, host, target, target.captureMicros, groups, -1n)
}

function videoFetches(session: FakeSession): string[] {
  return session.fetches.filter((fetch) => fetch.startsWith('video '))
}

test('a review of a broadcast that is not live fetches every window to the last group, then reaches the end', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const { host, played, ended, calls } = recordingHost(tracks)
  const review = reviewOf(FIRST_GROUP, session, vodTimeline(tracks), host, groupStore())

  // Act
  review.start()
  const throughMicros = await ended

  // Assert: the first window is the target group alone, and the newest group is fetched as well, rather than waited on to close
  expect(played).toEqual([100n, 101n, 106n])
  expect(throughMicros).toBe(groupStartMicros(FIRST_GROUP, LAST_GROUP))
  await expect.poll(() => calls.windowsEnded).toBe(1)
})

test('a review that has ended does not tell the host its windows have ended', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const { host, calls } = recordingHost(tracks)
  const review = reviewOf(LAST_GROUP, session, vodTimeline(tracks), host, groupStore())
  review.start()

  // Act: the next review replaces this one before its window is played
  review.end()
  await expect.poll(() => videoFetches(session)).toHaveLength(1)
  await new Promise((resolve) => setTimeout(resolve, 100))

  // Assert
  expect(calls.windowsEnded).toBe(0)
})

test('a review the page ends as its window starts plays nothing', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const { host, played } = recordingHost(tracks)
  const review = reviewOf(FIRST_GROUP, session, vodTimeline(tracks), host, groupStore())
  const started = new Promise<void>((resolve) => {
    host.windowStarted = () => {
      review.end()
      resolve()
    }
  })

  // Act
  review.start()
  await started
  await settle()

  // Assert
  expect(played).toEqual([])
})

test('a paused review fetches its group and the two it was moving toward, not the window after it', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const { host, played } = recordingHost(tracks, true)
  const review = reviewOf(105, session, vodTimeline(tracks), host, groupStore())

  // Act
  review.start()

  // Assert
  await expect.poll(() => videoFetches(session)).toEqual(['video 105-105', 'video 104-104', 'video 103-103'])
  expect(played).toEqual([105n])
})

test('a review of a group an earlier review fetched beside it plays without fetching it again', async () => {
  // Arrange: a paused review of group 105 has fetched groups 104 and 103 as well
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const timeline = vodTimeline(tracks)
  const { host, played } = recordingHost(tracks, true)
  const groups = groupStore()
  const first = reviewOf(105, session, timeline, host, groups)
  first.start()
  await expect.poll(() => videoFetches(session)).toHaveLength(3)
  first.end()

  // Act
  reviewOf(104, session, timeline, host, groups).start()

  // Assert: group 104 plays from the store, and only group 102 is new beside it
  await expect.poll(() => played).toEqual([105n, 104n])
  await expect
    .poll(() => videoFetches(session))
    .toEqual(['video 105-105', 'video 104-104', 'video 103-103', 'video 102-102'])
})

test('a rewind asks for a track in the namespace its catalog entry names, and for the others in the catalog namespace', async () => {
  // Arrange: a live broadcast, paused, whose video another broadcast publishes
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(undefined).map((track) =>
    track.name === 'video' ? { ...track, namespace: 'source/camera' } : track
  )
  const subscriptions = new TrackSubscriptions(session.context(), () => {})
  for (const track of tracks) {
    await subscriptions.subscribe(track.name as 'video' | 'audio', track.name, track, () => {})
  }
  subscriptions.pauseForward()
  const { host } = recordingHost(tracks, true)
  const review = reviewOf(105, session, vodTimeline(tracks), host, groupStore(), subscriptions)

  // Act
  review.start()

  // Assert
  await expect
    .poll(() => [...new Set(session.requests)].sort())
    .toEqual([
      'FETCH room/audio',
      'FETCH source/camera/video',
      'TRACK_STATUS room/audio',
      'TRACK_STATUS source/camera/video'
    ])
  review.end()
})

test('a review of a track with the name of an earlier one in another namespace fetches its own group', async () => {
  // Arrange: group 105 of the catalog namespace's video is held by the store
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const timeline = vodTimeline(tracks)
  const groups = groupStore()
  const first = reviewOf(105, session, timeline, recordingHost(tracks, true).host, groups)
  first.start()
  await expect.poll(() => videoFetches(session)).toHaveLength(3)
  first.end()
  const moved = tracks.map((track) => ({ ...track, namespace: 'source/camera' }))

  // Act
  const second = reviewOf(105, session, timeline, recordingHost(moved, true).host, groups)
  second.start()

  // Assert
  await expect.poll(() => session.requests).toContain('FETCH source/camera/video')
  second.end()
})

test('a review of sound from another broadcast fetches the audio groups of the video capture times', async () => {
  // Arrange: the microphone's broadcast numbers its groups from 500
  const audio = Array.from({ length: LAST_GROUP - FIRST_GROUP + 1 }, (_, index) =>
    receivedObject(500n + BigInt(index), 0n, groupStartMicros(FIRST_GROUP, FIRST_GROUP + index))
  )
  const session = new FakeSession(undefined, [], { video: vodObjects().video, audio })
  const timeline = vodTimeline()
  for (const { groupId, locHeader } of audio) {
    timeline.audio.record(groupId, locHeader)
  }
  const tracks = vodTracks(undefined).map((track) =>
    track.name === 'audio' ? { ...track, namespace: 'source/mic' } : track
  )
  const { host, windows } = recordingHost(tracks, true)
  const review = reviewOf(105, session, timeline, host, groupStore())

  // Act
  review.start()

  // Assert
  await expect.poll(() => windows[0]?.audio.map(({ groupId }) => groupId)).toEqual([505n])
  review.end()
})

test('a rewind to before the join fetches the audio of another broadcast that shares group IDs by ID', async () => {
  // Arrange: the viewer joined at group 108, so only the audio starts from there on are known
  const session = new FakeSession(undefined, [], vodObjects())
  const timeline = vodTimeline()
  for (const { groupId, locHeader } of vodObjects().audio.slice(-2)) {
    timeline.audio.record(groupId, locHeader)
  }
  const tracks = vodTracks(undefined).map((track) =>
    track.name === 'audio' ? { ...track, namespace: 'source/mic' } : track
  )
  const { host, windows } = recordingHost(tracks, true)
  const review = reviewOf(103, session, timeline, host, groupStore())

  // Act
  review.start()

  // Assert
  await expect.poll(() => windows[0]?.audio.map(({ groupId }) => groupId)).toEqual([103n])
  review.end()
})

test('an audio group TRACK_STATUS saw late leaves another broadcast that shares group IDs fetched by ID', async () => {
  // Arrange: the newest 2 s group began 540 ms ago; the viewer joined at group 108, and a poll sees group 110
  const nowMs = Math.floor(monotonicUnixMicros() / 1_000)
  const startMs = (groupId: number) => nowMs - 540 - (110 - groupId) * GROUP_MS
  const ids = [103, 104, 105, 106, 107, 108, 109, 110]
  const objects = ids.map((groupId) => receivedObject(BigInt(groupId), 0n, startMs(groupId) * 1_000))
  const session = new FakeSession(undefined, [], { video: objects, audio: objects })
  const timeline = followingVideoTimeline()
  timeline.replaceMediaTimeline(timelineAt(ids.map((groupId) => [groupId, startMs(groupId)])), roomTrack('video'))
  for (const { groupId, locHeader } of [objects[5], objects[6], receivedObject(109n, 1n, nowMs * 1_000)]) {
    timeline.audio.record(groupId, locHeader)
  }
  timeline.audio.recordLiveGroup(110n)
  const tracks = vodTracks(undefined).map((track) =>
    track.name === 'audio' ? { ...track, namespace: 'source/mic' } : track
  )
  const { host, windows } = recordingHost(tracks, true)
  const review = reviewOf(104, session, timeline, host, groupStore(), undefined, startMs(104) * 1_000)

  // Act
  review.start()

  // Assert
  await expect.poll(() => windows[0]?.audio.map(({ groupId }) => groupId)).toEqual([104n])
  review.end()
})

test('a review through groups whose camera was off plays their sound and reaches the end', async () => {
  // Arrange: groups 101 to 105 have sound but no video
  const session = new FakeSession(undefined, [], vodObjects([101, 102, 103, 104, 105]))
  const tracks = vodTracks(20_000)
  const { host, played, windows, ended } = recordingHost(tracks)
  const review = reviewOf(FIRST_GROUP, session, vodTimeline(tracks), host, groupStore())

  // Act
  review.start()
  await ended

  // Assert
  expect(played).toEqual([100n, 101n, 106n])
  expect(windows[1].frames).toHaveLength(0)
  expect(windows[1].audio.map(({ groupId }) => groupId)).toEqual([101n, 102n, 103n, 104n, 105n])
})

test('a review of a broadcast that is not live plays on past a group it lacks and forgets none', async () => {
  // Arrange: group 105 has neither video nor sound
  const session = new FakeSession(undefined, [], vodObjects([105], [105]))
  const tracks = vodTracks(20_000)
  const timeline = vodTimeline(tracks)
  const { host, played, ended } = recordingHost(tracks)
  const review = reviewOf(105, session, timeline, host, groupStore())

  // Act
  review.start()
  await ended

  // Assert
  expect(played).toEqual([105n, 106n])
  expect(timeline.groups.resolveSeekTarget(0)?.groupId).toBe(BigInt(FIRST_GROUP))
})

test('a live review of a group it finds nothing of forgets that group alone and resumes after it', async () => {
  // Arrange: group 105 has neither video nor sound, and the audio track has moved on past it
  const session = new FakeSession(undefined, [], vodObjects([105], [105]))
  const timeline = vodTimeline()
  timeline.audio.recordLiveGroup(BigInt(LAST_GROUP))
  const { host, seeks } = recordingHost(vodTracks(undefined))
  const review = reviewOf(105, session, timeline, host, groupStore())

  // Act
  review.start()

  // Assert
  await expect.poll(() => seeks).toEqual([groupStartMicros(FIRST_GROUP, 106)])
  expect(timeline.groups.resolveSeekTarget(groupStartMicros(FIRST_GROUP, 105))?.groupId).toBe(104n)
  expect(timeline.groups.resolveSeekTarget(0)).toBeUndefined()
  expect(timeline.groups.resolveSeekTarget(groupStartMicros(FIRST_GROUP, 100))?.groupId).toBe(BigInt(FIRST_GROUP))
})

for (const code of ['INTERNAL_ERROR', 'UNKNOWN_OBJECT_STATUS'] as const) {
  test(`a live review whose fetch the relay reset with ${code} because its range was evicted forgets the group and resumes after it`, async () => {
    // Arrange: the relay resets the fetch of group 105, and no sound of it is cached
    const session = new FakeSession(undefined, [], vodObjects([], [105]))
    session.fetchFailures.set('video 105-105', new StreamResetError(code, `fetch stream reset with ${code}`))
    const timeline = vodTimeline()
    timeline.audio.recordLiveGroup(BigInt(LAST_GROUP))
    const { host, seeks, failures } = recordingHost(vodTracks(undefined))
    const review = reviewOf(105, session, timeline, host, groupStore())

    // Act
    review.start()

    // Assert
    await expect.poll(() => seeks).toEqual([groupStartMicros(FIRST_GROUP, 106)])
    expect(failures).toEqual([])
  })
}

for (const [failure, error] of [
  ['a reset other than eviction', new StreamResetError('MALFORMED_TRACK', 'fetch stream reset with MALFORMED_TRACK')],
  ['a read failure', new Error('stream closed: connection lost')]
] as const) {
  test(`a live review whose fetch ends with ${failure} fails with it instead of skipping the group`, async () => {
    // Arrange: no sound of group 105 is cached, as in the eviction case
    const session = new FakeSession(undefined, [], vodObjects([], [105]))
    session.fetchFailures.set('video 105-105', error)
    const timeline = vodTimeline()
    timeline.audio.recordLiveGroup(BigInt(LAST_GROUP))
    const { host, seeks, failures } = recordingHost(vodTracks(undefined))
    const review = reviewOf(105, session, timeline, host, groupStore())

    // Act
    review.start()

    // Assert
    await expect.poll(() => failures).toEqual([error.message])
    expect(seeks).toEqual([])
  })
}

for (const code of [RequestErrorCode.TrackDoesNotExist, RequestErrorCode.NotSupported]) {
  test(`a live review whose fetch of a received track is refused with ${code} skips the group`, async () => {
    // Arrange: the video arrived live, and nobody serves group 105 any more
    const session = new FakeSession(undefined, [], vodObjects([], [105]))
    session.fetchFailures.set(
      'video 105-105',
      new RequestError('FETCH_ERROR', { errorCode: code, reasonPhrase: 'gone' })
    )
    const timeline = vodTimeline()
    timeline.audio.recordLiveGroup(BigInt(LAST_GROUP))
    const tracks = vodTracks(undefined)
    const subscriptions = new TrackSubscriptions(
      new FakeSession(undefined, [receivedObject(1n, 0n)]).context(),
      () => {}
    )
    await subscriptions.subscribe('video', 'video', tracks[0], () => {})
    await expect.poll(() => subscriptions.hasReceived({ name: 'video', track: tracks[0] })).toBe(true)
    await subscriptions.unsubscribeAll()
    const { host, seeks, failures } = recordingHost(tracks)
    const review = reviewOf(105, session, timeline, host, groupStore(), subscriptions)

    // Act
    review.start()

    // Assert
    await expect.poll(() => seeks).toEqual([groupStartMicros(FIRST_GROUP, 106)])
    expect(failures).toEqual([])
  })
}

test('a live review of a track nobody ever published fails with TRACK_DOES_NOT_EXIST', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], vodObjects([], [105]))
  const error = new RequestError('FETCH_ERROR', {
    errorCode: RequestErrorCode.TrackDoesNotExist,
    reasonPhrase: 'track does not exist'
  })
  session.fetchFailures.set('video 105-105', error)
  const timeline = vodTimeline()
  timeline.audio.recordLiveGroup(BigInt(LAST_GROUP))
  const { host, seeks, failures } = recordingHost(vodTracks(undefined))
  const review = reviewOf(105, session, timeline, host, groupStore())

  // Act
  review.start()

  // Assert
  await expect.poll(() => failures).toEqual([error.message])
  expect(seeks).toEqual([])
})

test('a review of a broadcast without video plays its sound window by window to the end', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], { audio: vodObjects().audio })
  const tracks = vodTracks(20_000).filter(({ name }) => name === 'audio')
  const { host, played, windows, ended } = recordingHost(tracks)
  const review = reviewOf(FIRST_GROUP, session, audioOnlyTimeline(tracks), host, groupStore())

  // Act
  review.start()
  const throughMicros = await ended

  // Assert
  expect(played).toEqual([100n, 101n, 106n])
  expect(windows.map(({ frames }) => frames.length)).toEqual([0, 0, 0])
  expect(windows[1].audio.map(({ groupId }) => groupId)).toEqual([101n, 102n, 103n, 104n, 105n])
  expect(session.fetches).toEqual(['audio 100-100', 'audio 101-105', 'audio 106-109'])
  expect(throughMicros).toBe(groupStartMicros(FIRST_GROUP, LAST_GROUP))
})

test('a live review without video of a group it finds no sound of forgets that group and resumes after it', async () => {
  // Arrange: group 105 has no sound
  const session = new FakeSession(undefined, [], { audio: vodObjects([], [105]).audio })
  const timeline = audioOnlyTimeline()
  const tracks = vodTracks(undefined).filter(({ name }) => name === 'audio')
  const { host, seeks } = recordingHost(tracks)
  const review = reviewOf(105, session, timeline, host, groupStore())

  // Act
  review.start()

  // Assert
  await expect.poll(() => seeks).toEqual([groupStartMicros(FIRST_GROUP, 106)])
  expect(timeline.groups.resolveSeekTarget(groupStartMicros(FIRST_GROUP, 105))?.groupId).toBe(104n)
})

test('a live review of a newest group the publisher ended plays it and catches up to live', async () => {
  // Arrange: audio-only groups 100 to 109, with the newest ended by End of Group
  const session = new FakeSession(undefined, [], { audio: vodObjects([], []).audio })
  const tracks = vodTracks(undefined).filter(({ name }) => name === 'audio')
  const timeline = audioOnlyTimeline()
  timeline.groups.endGroup(BigInt(LAST_GROUP))
  timeline.audio.endGroup(BigInt(LAST_GROUP))
  const { host, played, caughtUp } = recordingHost(tracks)
  const review = reviewOf(LAST_GROUP, session, timeline, host, groupStore())

  // Act
  review.start()

  // Assert: the ended newest group plays, then the host catches up with its end instead of waiting
  await expect.poll(() => caughtUp).toEqual([groupStartMicros(FIRST_GROUP, LAST_GROUP)])
  expect(played).toEqual([BigInt(LAST_GROUP)])
})

test('a live review of an open newest group keeps waiting for it to close', async () => {
  // Arrange: audio-only groups 100 to 109, with the newest still open
  const session = new FakeSession(undefined, [], { audio: vodObjects([], []).audio })
  const tracks = vodTracks(undefined).filter(({ name }) => name === 'audio')
  const timeline = audioOnlyTimeline()
  const { host, played, caughtUp } = recordingHost(tracks)
  const review = reviewOf(LAST_GROUP - 1, session, timeline, host, groupStore())

  // Act
  review.start()
  await expect.poll(() => played).toEqual([108n])
  await new Promise((resolve) => setTimeout(resolve, 250))

  // Assert: the review waits for the open group's End of Group and has not caught up
  expect(played).toEqual([108n])
  expect(caughtUp).toEqual([])
})

test("a frame step at a group's end lands on the nearest frame of the group beside it", async () => {
  // Arrange: every group holds one frame, so each step leaves its group
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const { host } = recordingHost(tracks, true)
  const review = reviewOf(105, session, vodTimeline(tracks), host, groupStore())
  const shownMicros = groupStartMicros(FIRST_GROUP, 105)

  // Act
  const forward = await review.steppedFrame(shownMicros, 1)
  const back = await review.steppedFrame(shownMicros, -1)

  // Assert
  expect(forward).toBe(groupStartMicros(FIRST_GROUP, 106))
  expect(back).toBe(groupStartMicros(FIRST_GROUP, 104))
})

test('a frame step past the first or the last group finds no frame', async () => {
  // Arrange
  const session = new FakeSession(undefined, [], vodObjects())
  const tracks = vodTracks(20_000)
  const { host } = recordingHost(tracks, true)
  const review = reviewOf(105, session, vodTimeline(tracks), host, groupStore())

  // Act
  const beforeFirst = await review.steppedFrame(groupStartMicros(FIRST_GROUP, FIRST_GROUP), -1)
  const afterLast = await review.steppedFrame(groupStartMicros(FIRST_GROUP, LAST_GROUP), 1)

  // Assert
  expect(beforeFirst).toBeUndefined()
  expect(afterLast).toBeUndefined()
})

// 24 fps frames stamped on arrival: the spacing is uneven.
const TIMES = [1_000_000, 1_041_000, 1_090_000, 1_125_000]

test('a step forward lands on the frame after the one shown', () => {
  // Act / Assert
  expect(steppedFrameMicros(TIMES, 1_041_000, 1)).toBe(1_090_000)
})

test('a step back lands on the frame before the one shown', () => {
  // Act / Assert
  expect(steppedFrameMicros(TIMES, 1_090_000, -1)).toBe(1_041_000)
})

test('a step past either end of the group finds no frame', () => {
  // Act / Assert
  expect(steppedFrameMicros(TIMES, 1_125_000, 1)).toBeUndefined()
  expect(steppedFrameMicros(TIMES, 1_000_000, -1)).toBeUndefined()
})
