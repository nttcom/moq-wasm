import { expect, test } from '@playwright/test'
import { createBroadcast, type LocalSource, type LocalBroadcast } from './localBroadcast'
import { FakeCaptureEnvironment, FakeTrack } from './testing/fakeCaptureEnvironment'
import { settle } from '../testing/settle'
import { collectReportedErrors } from './internal/testing/reportedErrors'
import type { AudioProcessor } from './audioProcessor'
import { RequestError } from '../core/requestError'

const reported = collectReportedErrors()

let environment: FakeCaptureEnvironment

async function withNow<T>(now: number | (() => number), action: () => Promise<T>): Promise<T> {
  const original = Date.now
  Date.now = typeof now === 'function' ? now : () => now
  try {
    return await action()
  } finally {
    Date.now = original
  }
}

test.beforeEach(() => {
  environment = FakeCaptureEnvironment.install()
})

test.afterEach(() => {
  environment.uninstall()
})

async function cameraSource(camera: FakeTrack): Promise<LocalSource> {
  const broadcast = await createBroadcast(environment.session, ['room'])
  return broadcast.addSource('camera', { video: camera as unknown as MediaStreamTrack })
}

class FakeAudioProcessor {
  readonly made: FakeTrack[] = []
  readonly closed: FakeTrack[] = []
  private held: Promise<void> | undefined

  readonly process: AudioProcessor = async () => {
    const track = new FakeTrack('audio')
    this.made.push(track)
    const held = this.held
    this.held = undefined
    await held
    return { track: track as unknown as MediaStreamTrack, close: () => this.closed.push(track) }
  }

  hold(): () => void {
    const release = Promise.withResolvers<void>()
    this.held = release.promise
    return release.resolve
  }
}

async function microphoneSource(microphone: FakeTrack, processor?: FakeAudioProcessor): Promise<LocalSource> {
  const broadcast = await createBroadcast(environment.session, ['room'])
  return broadcast.addSource('microphone', {
    audio: microphone as unknown as MediaStreamTrack,
    audioProcessor: processor?.process
  })
}

function holdRemoval(): () => void {
  const removal = Promise.withResolvers<void>()
  environment.broadcast.sources[0].removal = removal.promise
  return removal.resolve
}

test('setVideoEncoding during a video removal starts no encoder for the removed track', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const source = await cameraSource(camera)
  const finishRemoval = holdRemoval()
  const removing = source.setVideo(false)
  await settle()

  // Act
  source.setVideoEncoding({ main: { bitrate: 500_000 } })
  finishRemoval()
  await removing
  await settle()

  // Assert
  expect(environment.encoders(camera)).toHaveLength(0)
})

test('a video set during a video removal is published and previewed after it', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  const next = new FakeTrack('video')
  const source = await cameraSource(camera)
  const finishRemoval = holdRemoval()
  const removing = source.setVideo(false)
  await settle()

  // Act
  const replacing = source.setVideo(next as unknown as MediaStreamTrack)
  finishRemoval()
  await Promise.all([removing, replacing])
  await source.setMuted('video', true)
  await source.setMuted('video', false)

  // Assert: the unmute encodes the track set during the removal
  expect(source.stream.getVideoTracks()).toEqual([next])
  expect(environment.encoders(next)).toHaveLength(1)
})

test('the video is encoded while a subscriber takes its CMAF sibling and not its LOC track', async () => {
  // Arrange
  const camera = new FakeTrack('video')
  await cameraSource(camera)
  const [encoder] = environment.encoders(camera)
  environment.broadcast.onDemandChange('camera', false)
  environment.broadcast.onDemandChange('camera_cmaf', false)

  // Act
  environment.broadcast.onDemandChange('camera_cmaf', true)
  environment.broadcast.onDemandChange('camera', false)

  // Assert
  expect(encoder.messages.filter(({ type }) => type === 'wanted').at(-1)).toMatchObject({ rendition: 0, wanted: true })
})

test("a shared screen's still picture is repeated and listed so, and a camera's is not", async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const camera = new FakeTrack('video')
  const screen = new FakeTrack('video', { displaySurface: 'monitor' })

  // Act
  await broadcast.addSource('camera', { video: camera as unknown as MediaStreamTrack })
  await broadcast.addSource('screen', { video: screen as unknown as MediaStreamTrack })

  // Assert: `addSource` takes the repeat after the bitrate and the frame rate
  const repeats = (track: FakeTrack) =>
    environment.encoders(track)[0].messages.some(({ resendStillFrames }) => resendStillFrames)
  expect([repeats(camera), repeats(screen)]).toEqual([false, true])
  expect(environment.broadcast.addedSources.map((args) => args[4])).toEqual([undefined, 1_000])
})

test('a source sends its audio in datagrams only when it asks for them', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const audio = () => new FakeTrack('audio') as unknown as MediaStreamTrack

  // Act
  await broadcast.addSource('default', { audio: audio() })
  await broadcast.addSource('stream', { audio: audio(), audioDelivery: 'stream' })
  await broadcast.addSource('datagram', { audio: audio(), audioDelivery: 'datagram' })

  // Assert: `addSource` takes whether the audio travels in datagrams after `cmaf`
  expect(environment.broadcast.addedSources.map((args) => args[7])).toEqual([false, false, true])
})

test('a source skips the silence of its audio only when it asks to', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const tracks = [new FakeTrack('audio'), new FakeTrack('audio')]

  // Act
  await broadcast.addSource('music', { audio: tracks[0] as unknown as MediaStreamTrack })
  await broadcast.addSource('microphone', { audio: tracks[1] as unknown as MediaStreamTrack, skipSilence: true })

  // Assert
  const skipping = tracks.map((track) => environment.encoders(track)[0].messages[0].skipSilence)
  expect(skipping).toEqual([false, true])
})

test('a source marks its audio as DRED only when it asks for it', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const camera = () => new FakeTrack('video') as unknown as MediaStreamTrack

  // Act
  await broadcast.addSource('default', { video: camera() })
  await broadcast.addSource('datagram', { video: camera(), audioDelivery: 'datagram' })
  await broadcast.addSource('dred', { video: camera(), audioDelivery: 'datagram', dred: true })

  // Assert: `addSource` takes whether the audio carries DRED after whether it travels in datagrams
  expect(environment.broadcast.addedSources.map((args) => args[8])).toEqual([false, false, true])
})

test('addSource rejects DRED on stream audio before capturing anything', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])

  // Act
  const added = broadcast.addSource('microphone', { audio: true, dred: true })

  // Assert
  await expect(added).rejects.toThrow("dred takes audioDelivery: 'datagram'")
  expect(environment.capturedTracks).toEqual([])
  expect(environment.broadcast.addedSources).toEqual([])
})

test('addSource rejects DRED together with skipSilence before capturing anything', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])

  // Act
  const added = broadcast.addSource('microphone', {
    audio: true,
    audioDelivery: 'datagram',
    dred: true,
    skipSilence: true
  })

  // Assert
  await expect(added).rejects.toThrow('dred does not take skipSilence')
  expect(environment.capturedTracks).toEqual([])
  expect(environment.broadcast.addedSources).toEqual([])
})

test('addSource rejects and releases the camera when the broadcast closes while its tracks are declared', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const declaring = Promise.withResolvers<void>()
  environment.broadcast.declaring = declaring.promise
  const adding = broadcast.addSource('camera', { video: true })
  await environment.broadcast.declareCalled

  // Act
  await broadcast.close()
  declaring.resolve()

  // Assert
  await expect(adding).rejects.toThrow('the broadcast is closed')
  expect(environment.capturedTracks.map(({ stopped }) => stopped)).toEqual([true])
  expect(environment.workers).toEqual([])
  expect(broadcast.source('camera')).toBeUndefined()
})

test('close closes the native broadcast once, after the sources are removed', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.addSource('camera', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  const finishRemoval = holdRemoval()

  // Act
  const closing = broadcast.close()
  await settle()
  const closesDuringRemoval = environment.broadcast.closes
  finishRemoval()
  await closing
  await broadcast.close()

  // Assert
  expect([closesDuringRemoval, environment.broadcast.closes]).toEqual([0, 1])
})

test('close closes the native broadcast after every source closes, and rejects when one does not close', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.addSource('camera', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  await broadcast.addSource('screen', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  const failure = new Error('the camera would not close')
  const cameraRemoval = Promise.withResolvers<void>()
  const screenRemoval = Promise.withResolvers<void>()
  environment.broadcast.sources[0].removal = cameraRemoval.promise
  environment.broadcast.sources[1].removal = screenRemoval.promise

  // Act
  const closing = broadcast.close()
  await settle()
  cameraRemoval.reject(failure)
  await settle()
  const closesWhileTheScreenCloses = environment.broadcast.closes
  screenRemoval.resolve()
  const closingFailure = await closing.then(
    () => undefined,
    (error: unknown) => error
  )

  // Assert: the failure reaches the caller, after the screen and the native broadcast closed
  expect(closingFailure).toBe(failure)
  expect([closesWhileTheScreenCloses, environment.broadcast.closes]).toEqual([0, 1])
})

test("close stops the source's captured camera even when its encoding fails to close", async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const source = await broadcast.addSource('camera', { video: true })
  const [camera] = environment.capturedTracks
  const failure = new Error('the encoder would not close')
  const removal = Promise.withResolvers<void>()
  environment.broadcast.sources[0].removal = removal.promise
  const closing = broadcast.close()
  await settle()

  // Act
  removal.reject(failure)
  const closingFailure = await closing.then(
    () => undefined,
    (error: unknown) => error
  )

  // Assert: the captured track is stopped and leaves the preview, and the failure still reaches the caller
  expect(closingFailure).toBe(failure)
  expect([camera.stopped, source.stream.getVideoTracks()]).toEqual([true, []])
})

test('a source that close finds not yet listed is not left publishing', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const declaring = Promise.withResolvers<void>()
  environment.broadcast.declaring = declaring.promise
  const adding = broadcast.addSource('camera', { video: true })
  await environment.broadcast.declareCalled

  // Act: close runs right after the source is made, before addSource resolves
  const closing = declaring.promise.then(() => broadcast.close())
  declaring.resolve()
  await Promise.allSettled([adding, closing])

  // Assert
  expect(environment.capturedTracks.map(({ stopped }) => stopped)).toEqual([true])
  expect(broadcast.source('camera')).toBeUndefined()
})

for (const [pending, start] of [
  ['removeSource', (broadcast: LocalBroadcast) => broadcast.removeSource('camera')],
  ['close', (broadcast: LocalBroadcast) => broadcast.close()]
] as const) {
  test(`close resolves only once the source a pending ${pending} is removing released its camera`, async () => {
    // Arrange
    const broadcast = await createBroadcast(environment.session, ['room'])
    await broadcast.addSource('camera', { video: true })
    const [camera] = environment.capturedTracks
    const finishRemoval = holdRemoval()
    const removing = start(broadcast)
    let resolved = false

    // Act
    const closing = broadcast.close().then(() => (resolved = true))
    await settle()
    const whileRemoving = [resolved, environment.broadcast.closes]
    finishRemoval()
    await Promise.all([removing, closing])

    // Assert
    expect(whileRemoving).toEqual([false, 0])
    expect([camera.stopped, environment.broadcast.closes]).toEqual([true, 1])
  })
}

test('createBroadcast offers each event timeline it is given, in order', async () => {
  // Act
  await createBroadcast(environment.session, ['room'], {
    eventTimelines: [
      { name: 'action', eventType: 'io.example.action.v1', priority: 0, retentionMs: 0 },
      { name: 'notes', eventType: 'io.example.notes.v1' }
    ]
  })

  // Assert
  expect(environment.broadcast.eventTimelines).toEqual([
    ['action', 'io.example.action.v1', 0, 0],
    ['notes', 'io.example.notes.v1', undefined, undefined]
  ])
})

test('createBroadcast refuses an event timeline priority past 255 without offering it', async () => {
  // Act
  const created = createBroadcast(environment.session, ['room'], {
    eventTimelines: [{ name: 'action', eventType: 'io.example.action.v1', priority: 256 }]
  })

  // Assert
  await expect(created).rejects.toBeInstanceOf(RangeError)
  expect(environment.broadcast.eventTimelines).toEqual([])
})

test('an onTrackEnded that throws is reported, the other listener is told and the source is still removed', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const source = await broadcast.addSource('camera', { video: true })
  const error = new Error('onTrackEnded bug')
  const heard: string[] = []
  source.listen({
    onTrackEnded: () => {
      throw error
    }
  })
  source.listen({ onTrackEnded: (kind) => heard.push(`track ${kind}`), onEnded: () => heard.push('ended') })

  // Act
  environment.capturedTracks[0].end()
  await settle()

  // Assert
  expect(reported).toEqual([error])
  expect(heard).toEqual(['track video', 'ended'])
  expect(broadcast.source('camera')).toBeUndefined()
})

test('an onError that throws is reported and the later failures still reach it', async () => {
  // Arrange
  const error = new Error('onError bug')
  const heard: unknown[] = []
  const broadcast = await createBroadcast(environment.session, ['room'], {
    onError: (failure) => {
      heard.push(String(failure))
      throw error
    }
  })
  await broadcast.addSource('camera', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  const encoder = environment.workers[0] as unknown as { onmessage(event: { data: object }): void }

  // Act
  encoder.onmessage({ data: { type: 'encoderError', rendition: 0, message: 'first' } })
  encoder.onmessage({ data: { type: 'encoderError', rendition: 0, message: 'second' } })

  // Assert
  expect(reported).toEqual([error, error])
  expect(heard).toEqual(['Error: video encoder 0: encoderError: first', 'Error: video encoder 0: encoderError: second'])
})

test("addSource encodes the processor's audio and previews the microphone's", async () => {
  // Arrange
  const microphone = new FakeTrack('audio')
  const processor = new FakeAudioProcessor()

  // Act
  const source = await microphoneSource(microphone, processor)

  // Assert
  expect(environment.encoders(processor.made[0])).toHaveLength(1)
  expect(environment.encoders(microphone)).toHaveLength(0)
  expect(source.stream.getAudioTracks()).toEqual([microphone])
})

test('setAudioProcessor switches the encoded audio and closes the previous processing', async () => {
  // Arrange
  const microphone = new FakeTrack('audio')
  const first = new FakeAudioProcessor()
  const second = new FakeAudioProcessor()
  const source = await microphoneSource(microphone, first)

  // Act
  await source.setAudioProcessor(second.process)
  await settle()

  // Assert
  expect(environment.encoders(second.made[0])).toHaveLength(1)
  expect(environment.encoders(first.made[0])).toHaveLength(0)
  expect(first.closed).toEqual(first.made)
})

test('setAudioProcessor(undefined) encodes the microphone as captured', async () => {
  // Arrange
  const microphone = new FakeTrack('audio')
  const processor = new FakeAudioProcessor()
  const source = await microphoneSource(microphone, processor)

  // Act
  await source.setAudioProcessor(undefined)
  await settle()

  // Assert
  expect(environment.encoders(microphone)).toHaveLength(1)
  expect(processor.closed).toEqual(processor.made)
})

test('a setAudioProcessor overtaken by a later one closes its processing and leaves the later one encoded', async () => {
  // Arrange
  const microphone = new FakeTrack('audio')
  const slow = new FakeAudioProcessor()
  const fast = new FakeAudioProcessor()
  const source = await microphoneSource(microphone)
  const releaseSlow = slow.hold()
  const overtaken = source.setAudioProcessor(slow.process)

  // Act
  await source.setAudioProcessor(fast.process)
  releaseSlow()
  await overtaken
  await settle()

  // Assert
  expect(slow.closed).toEqual(slow.made)
  expect(environment.encoders(fast.made[0])).toHaveLength(1)
  expect(fast.closed).toEqual([])
})

test('setAudio runs the new microphone through the processor and closes the old processing', async () => {
  // Arrange
  const processor = new FakeAudioProcessor()
  const next = new FakeTrack('audio')
  const source = await microphoneSource(new FakeTrack('audio'), processor)

  // Act
  await source.setAudio(next as unknown as MediaStreamTrack)
  await settle()

  // Assert
  expect(processor.made).toHaveLength(2)
  expect(environment.encoders(processor.made[1])).toHaveLength(1)
  expect(processor.closed).toEqual([processor.made[0]])
})

test('a failed microphone selection during removal leaves the source off', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const source = await broadcast.addSource('microphone', { audio: true })
  const [initial] = environment.capturedTracks
  const finishRemoval = holdRemoval()
  const removing = source.setAudio(false)
  await settle()
  navigator.mediaDevices.getUserMedia = async () => {
    throw new Error('unavailable')
  }

  // Act
  await expect(source.setAudio(true)).rejects.toThrow('unavailable')
  finishRemoval()
  await removing

  // Assert
  expect(initial.stopped).toBe(true)
  expect(source.stream.getAudioTracks()).toEqual([])
})

test('a slower setAudio does not replace a microphone set after it and stops the stale capture', async () => {
  // Arrange
  const source = await microphoneSource(new FakeTrack('audio'))
  const releaseSlowCapture = Promise.withResolvers<void>()
  let capture = 0
  const getUserMedia = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices)
  navigator.mediaDevices.getUserMedia = async (constraints) => {
    capture += 1
    if (capture === 1) {
      await releaseSlowCapture.promise
    }
    return getUserMedia(constraints)
  }
  const slow = source.setAudio(true)
  await settle()
  const fast = source.setAudio({ deviceId: { exact: 'manual' } })

  // Act
  await fast
  const [manual] = environment.capturedTracks
  releaseSlowCapture.resolve()
  await slow
  await settle()

  // Assert: the later microphone stays live and encoded, and the stale SDK capture is stopped
  const stale = environment.capturedTracks[1]
  expect(source.stream.getAudioTracks()).toEqual([manual])
  expect([manual.stopped, stale.stopped]).toEqual([false, true])
  expect(environment.encoders(manual as FakeTrack)).toHaveLength(1)
  expect(environment.encoders(stale as FakeTrack)).toHaveLength(0)
})

test('a setAudio that finishes after setAudio(false) does not turn the audio back on', async () => {
  // Arrange
  const source = await microphoneSource(new FakeTrack('audio'))
  const releaseCapture = Promise.withResolvers<void>()
  const getUserMedia = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices)
  navigator.mediaDevices.getUserMedia = async (constraints) => {
    await releaseCapture.promise
    return getUserMedia(constraints)
  }
  const setting = source.setAudio(true)
  await settle()
  const resetting = source.setAudio(false)

  // Act
  await resetting
  releaseCapture.resolve()
  await setting
  await settle()

  // Assert: the stale capture is stopped and its audio is not attached
  const [stale] = environment.capturedTracks
  expect(source.stream.getAudioTracks()).toEqual([])
  expect(stale.stopped).toBe(true)
  expect(environment.encoders(stale as FakeTrack)).toHaveLength(0)
})

test('removeSource closes the processing', async () => {
  // Arrange
  const processor = new FakeAudioProcessor()
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.addSource('microphone', { audio: true, audioProcessor: processor.process })

  // Act
  await broadcast.removeSource('microphone')

  // Assert
  expect(processor.closed).toEqual(processor.made)
  expect(environment.capturedTracks.map(({ stopped }) => stopped)).toEqual([true])
})

test('addSource rejects with the processor failure and releases the microphone', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const failure = new Error('no AudioWorklet')

  // Act
  const adding = broadcast.addSource('microphone', {
    audio: true,
    audioProcessor: () => Promise.reject(failure)
  })

  // Assert
  await expect(adding).rejects.toBe(failure)
  expect(environment.capturedTracks.map(({ stopped }) => stopped)).toEqual([true])
  expect(broadcast.source('microphone')).toBeUndefined()
})

test('the chat event timeline opens one group and sends each message as an object with T and the text', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], { offerChat: true })

  // Act
  await withNow(1_700_000_000_000, () => broadcast.eventTimeline('chat').send('hello'))

  // Assert: the offered track is registered with the defaults, then an empty opening group and the record
  expect(environment.publishedTracks.map(({ namespace, track, options }) => ({ namespace, track, options }))).toEqual([
    { namespace: ['room'], track: 'chat', options: { priority: undefined, retentionMs: undefined } }
  ])
  expect(environment.publishedTracks[0].writer.writes).toEqual([
    { payload: '[]', newGroup: true },
    { payload: '[{"T":1700000000000,"data":{"text":"hello"}}]', newGroup: false }
  ])
})

test('an offered event timeline publishes with its priority and retention and pushes records in call order', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], {
    eventTimelines: [
      { name: 'reaction', eventType: 'io.example.reaction.v1', priority: 0, retentionMs: 0 },
      { name: 'notes', eventType: 'io.example.notes.v1' }
    ]
  })
  const timeline = broadcast.eventTimeline('reaction')
  let now = 100

  // Act
  await withNow(
    () => (now += 1),
    async () => {
      const first = timeline.push({ emoji: '👍' })
      const second = timeline.push({ emoji: '👏' })
      await Promise.all([first, second])
    }
  )

  // Assert
  expect(broadcast.eventTimeline('reaction')).toBe(timeline)
  expect(environment.publishedTracks.map(({ namespace, track, options }) => ({ namespace, track, options }))).toEqual([
    { namespace: ['room'], track: 'reaction', options: { priority: 0, retentionMs: 0 } }
  ])
  expect(environment.publishedTracks[0].writer.writes).toEqual([
    { payload: '[]', newGroup: true },
    { payload: '[{"T":101,"data":{"emoji":"👍"}}]', newGroup: false },
    { payload: '[{"T":102,"data":{"emoji":"👏"}}]', newGroup: false }
  ])
})

test('eventTimeline throws for a timeline the broadcast does not offer and once the broadcast is closed', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], { offerChat: true })

  // Act / Assert
  expect(() => broadcast.eventTimeline('reaction')).toThrow(
    'the broadcast does not offer the event timeline "reaction"'
  )
  await broadcast.close()
  expect(() => broadcast.eventTimeline('chat')).toThrow('the broadcast is closed')
})

test('a timeline that could not be published rejects every push', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], {
    eventTimelines: [{ name: 'reaction', eventType: 'io.example.reaction.v1' }]
  })
  const failure = new Error('publish failed')
  environment.publishTrackFailure = failure

  // Act
  const pushed = broadcast.eventTimeline('reaction').push({ emoji: '👍' })

  // Assert
  await expect(pushed).rejects.toBe(failure)
})

test('a push whose data is not a finite JSON value rejects and a later push still writes', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], {
    eventTimelines: [{ name: 'reaction', eventType: 'io.example.reaction.v1' }]
  })
  const timeline = broadcast.eventTimeline('reaction')

  // Act
  await withNow(1_700_000_000_000, async () => {
    for (const data of [undefined, { count: 1n }, { nan: Number.NaN }, { fn: () => 1 }]) {
      await expect(timeline.push(data)).rejects.toBeInstanceOf(TypeError)
    }
    await timeline.push({ emoji: '👍', replyTo: undefined })
  })

  // Assert: only the finite JSON record reached the track, with JSON's omission of undefined properties
  expect(environment.publishedTracks[0].writer.writes).toEqual([
    { payload: '[]', newGroup: true },
    { payload: '[{"T":1700000000000,"data":{"emoji":"👍"}}]', newGroup: false }
  ])
})

test('publishTrack forwards its options to the native broadcast', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])

  // Act
  const writer = await broadcast.publishTrack('events', {
    retentionMs: 0,
    publish: true,
    datagram: true,
    priority: 7
  })

  // Assert
  expect(environment.publishedTracks).toHaveLength(1)
  expect(environment.publishedTracks[0]).toMatchObject({
    namespace: ['room'],
    track: 'events',
    options: { retentionMs: 0, priority: 7 },
    publish: true,
    datagram: true
  })
  expect(writer).toBe(environment.publishedTracks[0].writer)
})

test('a namespace or track the relay rejects rejects with a RequestError with its code', async () => {
  // Arrange
  const rejection = Object.assign(new Error('unauthorized'), { code: 0x1n })
  const refused = {
    broadcast: () => ({
      announce: async () => {
        throw rejection
      }
    })
  } as unknown as Parameters<typeof createBroadcast>[0]
  const broadcast = await createBroadcast(environment.session, ['room'])
  environment.publishTrackFailure = rejection

  // Act
  const errors = await Promise.all(
    [createBroadcast(refused, ['room']), broadcast.publishTrack('events', { publish: true })].map((refusal) =>
      refusal.catch((error: unknown) => error)
    )
  )

  // Assert
  expect(errors.map((error) => error instanceof RequestError && error.errorCode)).toEqual([0x1n, 0x1n])
})

test('publishTrack rejects a priority outside 0 to 255 without publishing', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])

  // Act / Assert
  await expect(broadcast.publishTrack('events', { priority: 256 })).rejects.toBeInstanceOf(RangeError)
  expect(environment.publishedTracks).toEqual([])
})

test('publishTrack rejects names the broadcast writes itself', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], {
    eventTimelines: [{ name: 'reaction', eventType: 'io.example.reaction.v1' }]
  })
  await broadcast.addSource('camera', {
    video: new FakeTrack('video') as unknown as MediaStreamTrack,
    renditions: [{ name: '360p', label: '360p', bitrate: 100_000, scaleResolutionDownBy: 2 }]
  })

  // Act / Assert
  for (const name of [
    '',
    'catalog',
    'chat',
    'camera_audio',
    'camera_cmaf',
    'camera_timeline',
    'reaction',
    'camera',
    'camera_360p'
  ]) {
    await expect(broadcast.publishTrack(name)).rejects.toThrow(`a track cannot be named ${JSON.stringify(name)}`)
  }
  expect(environment.publishedTracks).toEqual([])
})

test('publishTrack rejects once the broadcast is closed', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.close()

  // Act / Assert
  await expect(broadcast.publishTrack('events')).rejects.toThrow('the broadcast is closed')
  expect(environment.publishedTracks).toEqual([])
})

test('publishTrack rejects a track of a source being added, including its audio and renditions', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  const declaring = Promise.withResolvers<void>()
  environment.broadcast.declaring = declaring.promise
  const adding = broadcast.addSource('camera', {
    video: new FakeTrack('video') as unknown as MediaStreamTrack,
    renditions: [{ name: '360p', label: '360p', bitrate: 100_000, scaleResolutionDownBy: 2 }]
  })
  await environment.broadcast.declareCalled

  // Act / Assert
  try {
    for (const name of ['camera', 'camera_360p']) {
      await expect(broadcast.publishTrack(name)).rejects.toThrow('the broadcast already publishes a track of that name')
    }
    await expect(broadcast.publishTrack('camera_audio')).rejects.toThrow('a track cannot be named "camera_audio"')
  } finally {
    declaring.resolve()
    await adding
  }
})

test('addSource rejects a source or rendition that collides with a published raw track', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.publishTrack('camera')
  await broadcast.publishTrack('screen_360p')

  // Act / Assert
  await expect(
    broadcast.addSource('camera', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  ).rejects.toThrow('the broadcast already publishes a track of that name')
  await expect(
    broadcast.addSource('screen', {
      video: new FakeTrack('video') as unknown as MediaStreamTrack,
      renditions: [{ name: '360p', label: '360p', bitrate: 100_000, scaleResolutionDownBy: 2 }]
    })
  ).rejects.toThrow('the broadcast already publishes a track of that name')
  expect(environment.capturedTracks).toEqual([])
})

test('publishTrack takes a raw name again, also while the first call is pending', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])

  // Act
  const [first, second] = await Promise.all([broadcast.publishTrack('events'), broadcast.publishTrack('events')])

  // Assert
  expect(second).not.toBe(first)
  expect(environment.publishedTracks.map(({ track }) => track)).toEqual(['events', 'events'])
})

test('a failed publishTrack can be retried and keeps its name from sources', async () => {
  // Arrange: the native broadcast keeps a track whose PUBLISH failed
  const broadcast = await createBroadcast(environment.session, ['room'])
  const failure = new Error('publish failed')
  environment.publishTrackFailure = failure

  // Act
  await expect(broadcast.publishTrack('events')).rejects.toBe(failure)
  environment.publishTrackFailure = undefined
  await broadcast.publishTrack('events')

  // Assert
  expect(environment.publishedTracks.map(({ track }) => track)).toEqual(['events'])
  await expect(
    broadcast.addSource('events', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  ).rejects.toThrow('the broadcast already publishes a track of that name')
})

test('publishTrack rejects a track of a source until its removal ends', async () => {
  // Arrange: the removal of the camera would end a track published under its name
  const broadcast = await createBroadcast(environment.session, ['room'])
  await broadcast.addSource('camera', { video: new FakeTrack('video') as unknown as MediaStreamTrack })
  const removal = Promise.withResolvers<void>()
  environment.broadcast.sources[0].removal = removal.promise
  const removing = broadcast.removeSource('camera')

  // Act
  const during = broadcast.publishTrack('camera')

  // Assert
  await expect(during).rejects.toThrow('the broadcast already publishes a track of that name')
  removal.resolve()
  await removing
  await broadcast.publishTrack('camera')
  expect(environment.publishedTracks.map(({ track }) => track)).toEqual(['camera'])
})

test('publishTrack ends its track when the broadcast closes meanwhile', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'])

  // Act
  const publishing = broadcast.publishTrack('events')
  const closing = broadcast.close()

  // Assert
  await expect(publishing).rejects.toThrow('the broadcast is closed')
  await closing
  expect(environment.publishedTracks.map(({ writer }) => writer.ends)).toEqual([1])
})

test('closing the broadcast waits for a queued push and rejects later pushes', async () => {
  // Arrange
  const broadcast = await createBroadcast(environment.session, ['room'], { offerChat: true })
  const timeline = broadcast.eventTimeline('chat')
  let writesAtNativeClose = -1
  environment.broadcast.onClose = () => {
    writesAtNativeClose = environment.publishedTracks[0]?.writer.writes.length ?? -1
  }

  // Act
  await withNow(1_700_000_000_000, async () => {
    const sending = timeline.send('before close')
    await Promise.all([sending, broadcast.close()])
  })

  // Assert
  expect(writesAtNativeClose).toBe(2)
  expect(environment.publishedTracks[0].writer.writes).toEqual([
    { payload: '[]', newGroup: true },
    { payload: '[{"T":1700000000000,"data":{"text":"before close"}}]', newGroup: false }
  ])
  await expect(timeline.send('after close')).rejects.toThrow('the event timeline is closed')
})
