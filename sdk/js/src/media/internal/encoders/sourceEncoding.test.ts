import { expect, test } from '@playwright/test'
import { createBroadcast, type LocalBroadcast } from '../../localBroadcast'
import { FakeCaptureEnvironment, FakeTrack } from '../../testing/fakeCaptureEnvironment'
import { settle } from '../../../testing/settle'

/// A page without MediaStreamTrackProcessor, as Safari.
const WEB_AUDIO_GLOBALS = ['AudioContext', 'AudioWorkletNode'] as const

let environment: FakeCaptureEnvironment
const originals = new Map<string, PropertyDescriptor | undefined>()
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
  Reflect.deleteProperty(globalThis, 'MediaStreamTrackProcessor')
  const fakes = { AudioContext: FakeAudioContext, AudioWorkletNode: FakeAudioWorkletNode }
  for (const name of WEB_AUDIO_GLOBALS) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
    Object.defineProperty(globalThis, name, { value: fakes[name], configurable: true, writable: true })
  }
  contexts.length = 0
  workletPorts.length = 0
})

test.afterEach(() => {
  for (const [name, descriptor] of originals) {
    if (descriptor) {
      Object.defineProperty(globalThis, name, descriptor)
    } else {
      Reflect.deleteProperty(globalThis, name)
    }
  }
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
  const camera = new FakeTrack('video')
  const clone = new FakeTrack('video')
  const broadcast = await publishing('video', Object.assign(camera, { clone: () => clone }))
  const [worker] = environment.workers
  let terminated = false
  worker.terminate = () => {
    terminated = true
  }
  const sent = worker.messages.find(({ type }) => type === 'videoTrack')

  // Act
  await broadcast.removeSource('source')

  // Assert: the worker stops the clone it was given, which terminating it would leave running
  expect(sent?.track).toBe(clone)
  expect(worker.messages.at(-1)).toEqual({ type: 'stop' })
  expect(terminated).toBe(false)
})

test('without MediaStreamTrackProcessor the audio worker reads the PCM of an audio context closed with the source', async () => {
  // Arrange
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
