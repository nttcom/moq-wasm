import { expect, test } from '@playwright/test'
import {
  type MediaCatalogTrack,
  buildMsfCatalogJson,
  extractCatalogTracks,
  mediaTimelineOf,
  sourceTracks
} from './catalog'

const AUDIO_SPECIFIC_CONFIG = 'ERA='

let warnings: unknown[][]
let originalWarn: typeof console.warn

test.beforeEach(() => {
  warnings = []
  originalWarn = console.warn
  console.warn = (...args: unknown[]) => warnings.push(args)
})

test.afterEach(() => {
  console.warn = originalWarn
})

function catalogWithInitDataList(initDataList: unknown[]): unknown {
  return {
    version: 'draft-02',
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: true, codec: 'avc1.640028' },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true, codec: 'mp4a.40.2', initRef: 'audio' }
    ],
    initDataList
  }
}

test('a track takes the data of the inline entry its initRef names', () => {
  // Arrange
  const catalog = catalogWithInitDataList([
    { id: 'video_cmaf', type: 'inline', data: 'AAAA' },
    { id: 'audio', type: 'inline', data: AUDIO_SPECIFIC_CONFIG }
  ])

  // Act
  const [video] = extractCatalogTracks(catalog, 'video')
  const [audio] = extractCatalogTracks(catalog, 'audio')

  // Assert: a track without initRef has no init data and is not warned about
  expect(audio.initData).toBe(AUDIO_SPECIFIC_CONFIG)
  expect(video.initData).toBeUndefined()
  expect(warnings).toEqual([])
})

for (const [reference, initDataList] of [
  ['names no entry', [{ id: 'video_cmaf', type: 'inline', data: 'AAAA' }]],
  ['names an entry of a type the draft does not define', [{ id: 'audio', type: 'url', data: 'https://example.com/a' }]]
] as const) {
  test(`an initRef that ${reference} leaves the track without init data and warns`, () => {
    // Arrange
    const catalog = catalogWithInitDataList([...initDataList])

    // Act
    const [audio] = extractCatalogTracks(catalog, 'audio')

    // Assert
    expect(audio.initData).toBeUndefined()
    expect(warnings).toHaveLength(1)
  })
}

test('the written catalog names its version as the draft release, a string', () => {
  // Act
  const catalog = JSON.parse(buildMsfCatalogJson([{ name: 'video', packaging: 'loc', isLive: true }]))

  // Assert
  expect(catalog.version).toBe('draft-02')
})

test('the written catalog puts initDataList after tracks and leaves an empty one out', () => {
  // Arrange
  const audio = { name: 'audio', packaging: 'loc', isLive: true, initRef: 'audio' }
  const video = { name: 'video', packaging: 'loc', isLive: true }

  // Act
  const withInitData = buildMsfCatalogJson([audio], [{ id: 'audio', type: 'inline', data: AUDIO_SPECIFIC_CONFIG }])
  const withoutInitData = buildMsfCatalogJson([video])

  // Assert
  expect(Object.keys(JSON.parse(withInitData))).toEqual(['version', 'generatedAt', 'tracks', 'initDataList'])
  expect(Object.keys(JSON.parse(withoutInitData))).toEqual(['version', 'generatedAt', 'tracks'])
})

test('a video track keeps its alternate group and bitrate', () => {
  // Arrange
  const catalog = {
    version: 'draft-02',
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: true, altGroup: 1 },
      { name: 'video_480p', packaging: 'loc', role: 'video', isLive: true, altGroup: 1, bitrate: 1_200_000 }
    ]
  }

  // Act
  const [source, rendition] = extractCatalogTracks(catalog, 'video')

  // Assert
  expect(source.altGroup).toBe(1)
  expect(source.bitrate).toBeUndefined()
  expect(rendition.altGroup).toBe(1)
  expect(rendition.bitrate).toBe(1_200_000)
})

test('a track keeps whether it is live and the duration of one that is not', () => {
  // Arrange
  const catalog = {
    version: 1,
    isComplete: true,
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: false, trackDuration: 37_250 },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true }
    ]
  }

  // Act
  const [video, audio] = extractCatalogTracks(catalog)

  // Assert
  expect([video.isLive, video.trackDuration]).toEqual([false, 37_250])
  expect([audio.isLive, audio.trackDuration]).toEqual([true, undefined])
})

test("a video keeps the still frame repeat of this SDK's publisher, absent elsewhere", () => {
  // Arrange
  const catalog = {
    version: 1,
    tracks: [
      {
        name: 'screen',
        packaging: 'loc',
        role: 'video',
        isLive: true,
        'io.skyway.research.moqt.stillFrameRepeat': 1_000
      },
      { name: 'camera', packaging: 'loc', role: 'video', isLive: true }
    ]
  }

  // Act
  const [screen, camera] = extractCatalogTracks(catalog)

  // Assert
  expect([screen.stillFrameRepeat, camera.stillFrameRepeat]).toEqual([1_000, undefined])
})

test("an audio track keeps whether this SDK's publisher sends it in datagrams", () => {
  // Arrange
  const catalog = {
    version: 1,
    tracks: [
      { name: 'mic', packaging: 'loc', role: 'audio', isLive: true, 'io.skyway.research.moqt.datagram': true },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true }
    ]
  }

  // Act
  const [datagram, subgroup] = extractCatalogTracks(catalog)

  // Assert
  expect([datagram.datagram, subgroup.datagram]).toEqual([true, undefined])
})

test("an audio track keeps whether this SDK's publisher put DRED in its packets", () => {
  // Arrange
  const catalog = {
    version: 1,
    tracks: [
      { name: 'mic', packaging: 'loc', role: 'audio', isLive: true, 'io.skyway.research.moqt.dred': true },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true }
    ]
  }

  // Act
  const [dred, plain] = extractCatalogTracks(catalog)

  // Assert
  expect([dred.dred, plain.dred]).toEqual([true, undefined])
})

test('an event timeline keeps the type of its records', () => {
  // Arrange
  const catalog = {
    version: 1,
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: true },
      {
        name: 'chat',
        packaging: 'eventtimeline',
        eventType: 'io.skyway.research.moqt.chat.v1',
        isLive: true,
        depends: ['video']
      }
    ]
  }

  // Act
  const [video, chat] = extractCatalogTracks(catalog)

  // Assert
  expect([video.eventType, chat.eventType]).toEqual([undefined, 'io.skyway.research.moqt.chat.v1'])
})

function cameraAndScreenTracks({ withoutCamera = false } = {}): MediaCatalogTrack[] {
  const track = (name: string, packaging: string, altGroup?: number): MediaCatalogTrack => ({
    name,
    label: name,
    packaging,
    altGroup
  })
  return [
    ...(withoutCamera ? [] : [track('video', 'loc', 1), track('video_cmaf', 'cmaf', 2)]),
    track('video_low', 'loc', 1),
    track('video_low_cmaf', 'cmaf', 2),
    track('audio', 'loc'),
    track('screenshare', 'loc'),
    track('screenshare_audio', 'loc')
  ]
}

test('a source keeps its video, the renditions of its alternate group, its audio and their CMAF siblings', () => {
  // Arrange
  const tracks = cameraAndScreenTracks()

  // Act
  const camera = sourceTracks(tracks, { video: 'video', audio: 'audio' })
  const screen = sourceTracks(tracks, { video: 'screenshare', audio: 'screenshare_audio' })

  // Assert
  expect(camera.map(({ name }) => name).sort()).toEqual(['audio', 'video', 'video_cmaf', 'video_low', 'video_low_cmaf'])
  expect(screen.map(({ name }) => name).sort()).toEqual(['screenshare', 'screenshare_audio'])
})

test('a source whose video is absent keeps its audio', () => {
  // Arrange: the camera is muted while its microphone is not
  const tracks = cameraAndScreenTracks({ withoutCamera: true })

  // Act
  const camera = sourceTracks(tracks, { video: 'video', audio: 'audio' })

  // Assert
  expect(camera.map(({ name }) => name)).toEqual(['audio'])
})

test('the alternates of a source audio belong to it, apart from video alternates of the same number', () => {
  // Arrange: a translated broadcast numbers its languages altGroup 1, as the video's renditions are
  const track = (name: string, role: string, altGroup?: number): MediaCatalogTrack => ({
    name,
    label: name,
    packaging: 'loc',
    role,
    altGroup
  })
  const tracks = [
    track('video', 'video', 1),
    track('video_low', 'video', 1),
    track('audio', 'audio', 1),
    track('en', 'audio', 1),
    track('commentary', 'audio')
  ]

  // Act
  const source = sourceTracks(tracks, { video: 'video', audio: 'audio' })

  // Assert
  expect(source.map(({ name }) => name)).toEqual(['video', 'video_low', 'audio', 'en'])
})

test('a player finds the media timeline of its own source', () => {
  // Arrange
  const catalog = {
    tracks: [
      { name: 'screenshare', packaging: 'loc', role: 'video', isLive: true },
      { name: 'video', packaging: 'loc', role: 'video', isLive: true, renderGroup: 1 },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true, renderGroup: 1 },
      { name: 'screenshare_timeline', packaging: 'mediatimeline', isLive: true, depends: ['screenshare'] },
      { name: 'video_timeline', packaging: 'mediatimeline', isLive: true, depends: [1] }
    ]
  }

  // Act
  const timelineOf = (...names: string[]) =>
    mediaTimelineOf(
      catalog,
      extractCatalogTracks(catalog).filter(({ name }) => names.includes(name)),
      ['room']
    )
  const camera = timelineOf('video', 'audio')
  const cameraWithoutVideo = timelineOf('audio')
  const screen = timelineOf('screenshare')

  // Assert
  expect([camera, cameraWithoutVideo, screen].map((found) => found?.track.name)).toEqual([
    'video_timeline',
    'video_timeline',
    'screenshare_timeline'
  ])
})

test('a dependency on a render group names every other track of it', () => {
  // Arrange
  const catalog = {
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: true, renderGroup: 1 },
      { name: 'audio', packaging: 'loc', role: 'audio', isLive: true, renderGroup: 1 },
      { name: 'screenshare', packaging: 'loc', role: 'video', isLive: true, renderGroup: 2 },
      { name: 'timeline', packaging: 'mediatimeline', isLive: true, renderGroup: 1, depends: [1, 'screenshare'] }
    ]
  }

  // Act
  const [timeline] = extractCatalogTracks(catalog, 'mediatimeline')

  // Assert
  expect(timeline.depends).toEqual(['video', 'audio', 'screenshare'])
})

test('a media timeline depending on a renderGroup does not describe the same name in another namespace', () => {
  // Arrange: two broadcasts that name their video alike, and the timeline of the second in the catalog's namespace
  const catalog = {
    tracks: [
      { name: 'video', packaging: 'loc', role: 'video', isLive: true, renderGroup: 1 },
      { name: 'video', namespace: 'room/screen', packaging: 'loc', role: 'video', isLive: true, renderGroup: 2 },
      { name: 'timeline', packaging: 'mediatimeline', isLive: true, depends: [2] }
    ]
  }
  const [camera, screen] = extractCatalogTracks(catalog, 'video')

  // Act / Assert
  expect(mediaTimelineOf(catalog, [camera], ['room'])).toBeUndefined()
  expect(mediaTimelineOf(catalog, [screen], ['room'])?.covers).toEqual([{ name: 'video', namespace: 'room/screen' }])
})
