import { expect, test } from '@playwright/test'
import { createBroadcast, type LocalBroadcast, type LocalSource } from '../../localBroadcast'
import { FakeCaptureEnvironment, FakeTrack } from '../../testing/fakeCaptureEnvironment'
import { settle } from '../../../testing/settle'
import { replaceGlobals } from '../../../testing/replaceGlobals'

let environment: FakeCaptureEnvironment
let restoreGlobals = () => {}
const contexts: FakeAudioContext[] = []
/// The port each capture handed to its worklet node.
const workletPorts: unknown[] = []

class FakeAudioContext {
  closed = false
  readonly destination = {}
  readonly audioWorklet = { addModule: async () => {} }

  constructor() {
    contexts.push(this)
  }

  createMediaStreamSource() {
    return { connect() {}, disconnect() {} }
  }

  async resume(): Promise<void> {}

  async close(): Promise<void> {
    this.closed = true
  }
}

class FakeAudioWorkletNode {
  readonly port = { postMessage: (port: unknown) => workletPorts.push(port) }

  connect(): void {}
}

test.beforeEach(() => {
  environment = FakeCaptureEnvironment.install()
  restoreGlobals = replaceGlobals({ AudioContext: FakeAudioContext, AudioWorkletNode: FakeAudioWorkletNode })
  contexts.length = 0
  workletPorts.length = 0
})

test.afterEach(() => {
  restoreGlobals()
  environment.uninstall()
})

async function publishing(kind: 'video' | 'audio', track: FakeTrack): Promise<LocalBroadcast> {
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.addSource('source', { [kind]: track as unknown as MediaStreamTrack })
  await settle()
  return broadcast
}

test('without MediaStreamTrackProcessor the video worker reads a clone of the track and is told to stop', async () => {
  // Arrange
  Reflect.deleteProperty(globalThis, 'MediaStreamTrackProcessor')
  const camera = new FakeTrack('video')
  const clone = new FakeTrack('video')
  const broadcast = await publishing('video', Object.assign(camera, { clone: () => clone }))
  const [worker] = environment.workers
  let terminated = false
  worker.terminate = () => {
    terminated = true
  }
  const sent = worker.messages.find(({ type }) => type === 'start')

  // Act
  await broadcast.removeSource('source')

  // Assert: the worker stops the clone it was given, which terminating it would leave running
  expect(sent?.track).toBe(clone)
  expect(worker.messages.at(-1)).toEqual({ type: 'stop' })
  expect(terminated).toBe(false)
})

test('one message starts the video worker, with the main video before its renditions', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const camera = new FakeTrack('video')

  // Act
  await broadcast.addSource('source', {
    video: camera as unknown as MediaStreamTrack,
    main: { bitrate: 800_000 },
    renditions: [{ name: '360p', label: '360p', bitrate: 100_000, scaleResolutionDownBy: 2 }]
  })
  await settle()

  // Assert: keyframes come every 30 s unless the source sets an interval
  const [encoder] = environment.encoders(camera)
  expect(encoder.messages).toEqual([
    expect.objectContaining({
      type: 'start',
      keyframeIntervalMicros: 30_000_000,
      configs: [
        expect.objectContaining({ bitrate: 800_000 }),
        expect.objectContaining({ bitrate: 100_000, scaleResolutionDownBy: 2 })
      ],
      resendStillFrames: false
    })
  ])
})

test('without MediaStreamTrackProcessor the audio worker reads the PCM of an audio context closed with the source', async () => {
  // Arrange
  Reflect.deleteProperty(globalThis, 'MediaStreamTrackProcessor')
  const broadcast = await publishing('audio', new FakeTrack('audio'))
  const [worker] = environment.workers
  const sent = worker.messages as unknown as { audioPort?: unknown; skipSilence?: boolean }[]

  // Act
  await broadcast.removeSource('source')
  await settle()

  // Assert: the worker got the other end of the port the capture worklet posts to
  expect(sent).toHaveLength(1)
  expect(sent[0].audioPort).toBeInstanceOf(MessagePort)
  expect(sent[0].audioPort).not.toBe(workletPorts[0])
  expect(sent[0].skipSilence).toBe(false)
  expect(contexts.map((context) => context.closed)).toEqual([true])
})

test('a microphone replaced while unwanted starts no encoder', async () => {
  // Arrange
  const microphone = new FakeTrack('audio')
  const next = new FakeTrack('audio')
  const broadcast = await publishing('audio', microphone)
  const source = broadcast.source('source')!
  environment.broadcast.onDemandChange('source_audio', false)
  const workers = environment.workers.length

  // Act
  await source.setAudio(next as unknown as MediaStreamTrack)
  await settle()

  // Assert
  expect(environment.workers).toHaveLength(workers)
  expect(environment.encoders(next)).toHaveLength(0)
})

test('a microphone replaced while unwanted is encoded once wanted again', async () => {
  // Arrange
  const microphone = new FakeTrack('audio')
  const next = new FakeTrack('audio')
  const broadcast = await publishing('audio', microphone)
  const source = broadcast.source('source')!
  environment.broadcast.onDemandChange('source_audio', false)
  await source.setAudio(next as unknown as MediaStreamTrack)
  await settle()

  // Act
  environment.broadcast.onDemandChange('source_audio', true)
  await settle()

  // Assert
  expect(environment.encoders(next)).toHaveLength(1)
  expect(environment.encoders(microphone)).toHaveLength(0)
})

const CHANGES: { change: string; apply: (source: LocalSource, next: FakeTrack) => unknown }[] = [
  { change: 'track', apply: (source, next) => source.setVideo(next as unknown as MediaStreamTrack) },
  { change: 'encoding', apply: (source) => source.setVideoEncoding({ encoding: { codec: 'vp8' } }) }
]
for (const { change, apply } of CHANGES) {
  test(`after a new video ${change} an unwanted rendition stops once its key frame is in the catalog`, async () => {
    // Arrange: only the 720p rendition is watched
    const camera = new FakeTrack('video')
    const next = new FakeTrack('video')
    const broadcast = await createBroadcast(environment.session, ['room'])
    const source = await broadcast.addSource('source', {
      video: camera as unknown as MediaStreamTrack,
      renditions: [
        { name: '360p', label: '360p', bitrate: 100_000, scaleResolutionDownBy: 2 },
        { name: '720p', label: '720p', bitrate: 500_000, scaleResolutionDownBy: 4 }
      ]
    })
    await settle()
    environment.broadcast.onDemandChange('source', false)
    environment.broadcast.onDemandChange('source_360p', false)
    await apply(source, next)
    await settle()
    const [encoder] = [...environment.encoders(next), ...environment.encoders(camera)]
    const unwanted = () => encoder.messages.filter(({ type }) => type === 'wanted')
    const unwantedBeforeKeyFrames = unwanted()

    // Act
    for (const rendition of [0, 1, 2]) {
      encoder.outputKeyFrame(rendition, 'vp8')
    }

    // Assert
    expect(unwantedBeforeKeyFrames).toEqual([])
    expect(environment.broadcast.sources[0].videoCalls).toEqual([
      ['configure', 'vp8'],
      ['push'],
      ['configure', '360p', 'vp8'],
      ['push', '360p'],
      ['configure', '720p', 'vp8'],
      ['push', '720p']
    ])
    expect(unwanted()).toEqual([
      { type: 'wanted', rendition: 0, wanted: false },
      { type: 'wanted', rendition: 1, wanted: false }
    ])
  })
}

test('a rendition whose viewer leaves before its first key frame stops after it', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const broadcast = await publishing('video', camera)
  environment.broadcast.onDemandChange('source', true)
  broadcast.source('source')!.setVideoEncoding({ encoding: { codec: 'vp8' } })
  await settle()
  const [encoder] = environment.encoders(camera)
  const wanted = () => encoder.messages.filter(({ type }) => type === 'wanted')

  // Act
  environment.broadcast.onDemandChange('source', false)
  const beforeKeyFrame = wanted()
  encoder.outputKeyFrame(0, 'vp8')

  // Assert
  expect(beforeKeyFrame).toEqual([])
  expect(wanted()).toEqual([{ type: 'wanted', rendition: 0, wanted: false }])
})

test('a video replaced with no demand reported sends no wanted message to its new encoder', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const next = new FakeTrack('video')
  const broadcast = await publishing('video', camera)
  const source = broadcast.source('source')!

  // Act
  await source.setVideo(next as unknown as MediaStreamTrack)
  await settle()
  const [encoder] = environment.encoders(next)
  encoder.outputKeyFrame(0, 'vp8')

  // Assert
  expect(encoder.messages.filter(({ type }) => type === 'wanted')).toEqual([])
})

test('a rendition whose CMAF sibling is wanted stays wanted when the video is replaced', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const next = new FakeTrack('video')
  const broadcast = await createBroadcast(environment.session, ['room'])
  const source = await broadcast.addSource('source', {
    video: camera as unknown as MediaStreamTrack,
    renditions: [{ name: '360p', label: '360p', bitrate: 100_000, scaleResolutionDownBy: 2 }]
  })
  await settle()
  environment.broadcast.onDemandChange('source', false)
  environment.broadcast.onDemandChange('source_360p', false)
  environment.broadcast.onDemandChange('source_360p_cmaf', true)

  // Act
  await source.setVideo(next as unknown as MediaStreamTrack)
  await settle()
  const [encoder] = environment.encoders(next)
  encoder.outputKeyFrame(0, 'vp8')
  encoder.outputKeyFrame(1, 'vp8')

  // Assert
  expect(encoder.messages.filter(({ type }) => type === 'wanted')).toEqual([
    { type: 'wanted', rendition: 0, wanted: false }
  ])
})

test('a video removed while unwanted sends no wanted message to its next encoder', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const next = new FakeTrack('video')
  const broadcast = await publishing('video', camera)
  const source = broadcast.source('source')!
  environment.broadcast.onDemandChange('source', false)
  await source.setVideo(false)

  // Act
  await source.setVideo(next as unknown as MediaStreamTrack)
  await settle()
  const [encoder] = environment.encoders(next)
  encoder.outputKeyFrame(0, 'vp8')

  // Assert
  expect(encoder.messages.filter(({ type }) => type === 'wanted')).toEqual([])
})

test('a video muted and unmuted while unwanted sends no wanted message to its next encoder', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const next = new FakeTrack('video')
  const broadcast = await publishing('video', camera)
  const source = broadcast.source('source')!
  environment.broadcast.onDemandChange('source', false)
  await source.setMuted('video', true)
  await source.setMuted('video', false)

  // Act
  await source.setVideo(next as unknown as MediaStreamTrack)
  await settle()
  const [encoder] = environment.encoders(next)
  encoder.outputKeyFrame(0, 'vp8')

  // Assert
  expect(encoder.messages.filter(({ type }) => type === 'wanted')).toEqual([])
})
