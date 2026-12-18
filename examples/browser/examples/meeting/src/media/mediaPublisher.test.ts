import { expect, test } from '@playwright/test'
import { FakeCaptureEnvironment, FakeTrack } from '../../../../../../sdk/js/src/media/testing/fakeCaptureEnvironment'
import { settle } from '../../../../../../sdk/js/src/testing/settle'

let MediaPublisher: typeof import('./mediaPublisher').MediaPublisher
let environment: FakeCaptureEnvironment

test.beforeAll(async () => {
  // The publisher imports the page's error helper, which reads the document and the access mode at load.
  Object.defineProperty(globalThis, 'document', {
    value: { documentElement: { lang: 'en', dataset: {} } },
    configurable: true
  })
  Object.defineProperty(globalThis, 'window', {
    value: { location: { search: '?jwt=test', hash: '' } },
    configurable: true
  })
  Object.defineProperty(globalThis, 'localStorage', {
    value: { getItem: () => null, setItem: () => {} },
    configurable: true
  })
  ;({ MediaPublisher } = await import('./mediaPublisher'))
})

test.beforeEach(() => {
  environment = FakeCaptureEnvironment.install()
})

test.afterEach(() => {
  environment.uninstall()
})

test('a microphone selected while the ended one is being recaptured stays live and encoded', async () => {
  // Arrange
  const publisher = new MediaPublisher(['room'], {})
  const audioStreams: (MediaStream | null)[] = []
  const lost: number[] = []
  publisher.setHandlers({
    onLocalAudioStream: (stream) => audioStreams.push(stream),
    onMicrophoneLost: () => lost.push(1)
  })
  await publisher.start(environment.session)
  await publisher.startAudio()
  const initial = environment.capturedTracks[0]
  const recaptureCaptureStarted = Promise.withResolvers<void>()
  const finishRecaptureCapture = Promise.withResolvers<void>()
  let capture = 0
  const getUserMedia = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices)
  navigator.mediaDevices.getUserMedia = async (constraints) => {
    capture += 1
    if (capture === 1) {
      recaptureCaptureStarted.resolve()
      await finishRecaptureCapture.promise
    }
    return getUserMedia(constraints)
  }
  initial.end()
  await recaptureCaptureStarted.promise

  // Act
  await publisher.startAudio('manual')
  finishRecaptureCapture.resolve()
  await settle()

  // Assert
  const [manual, stale] = environment.capturedTracks.slice(1) as FakeTrack[]
  expect([manual.stopped, stale.stopped]).toEqual([false, true])
  expect(environment.encoders(manual)).toHaveLength(1)
  expect(environment.encoders(stale)).toHaveLength(0)
  expect(audioStreams.at(-1)?.getAudioTracks()).toEqual([manual])
  expect(lost).toEqual([])
})

test('a member who joined with datagram audio publishes the camera source with it', async () => {
  // Arrange
  const publisher = new MediaPublisher(['room'], { audioDelivery: 'datagram' })

  // Act
  await publisher.start(environment.session)

  // Assert: `addSource` takes whether the audio travels in datagrams after `cmaf`, then whether it carries DRED
  expect(environment.broadcast.addedSources.map((args) => [args[7], args[8]])).toEqual([[true, false]])
})

test('a member who joined with DRED audio publishes the camera source with it', async () => {
  // Arrange
  const publisher = new MediaPublisher(['room'], { audioDelivery: 'datagram', dred: true })

  // Act
  await publisher.start(environment.session)

  // Assert
  expect(environment.broadcast.addedSources.map((args) => [args[7], args[8]])).toEqual([[true, true]])
})

for (const skipSilence of [true, false]) {
  test(`a member who joined with skipSilence ${skipSilence} publishes the microphone with it`, async () => {
    // Arrange
    const publisher = new MediaPublisher(['room'], { skipSilence })
    await publisher.start(environment.session)

    // Act
    await publisher.startAudio()

    // Assert
    const [encoder] = environment.encoders(environment.capturedTracks[0] as FakeTrack)
    expect(encoder.messages).toContainEqual(expect.objectContaining({ skipSilence }))
  })
}
