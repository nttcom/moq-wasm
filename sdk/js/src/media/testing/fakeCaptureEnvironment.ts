import type { MoqSession, PublishTrackOptions } from '../../core/session'

const FAKED_GLOBALS = ['MediaStream', 'MediaStreamTrack', 'Worker', 'navigator', 'MediaStreamTrackProcessor'] as const

type Kind = 'video' | 'audio'

export class FakeTrack {
  stopped = false

  constructor(
    readonly kind: Kind,
    readonly settings: MediaTrackSettings = {}
  ) {}

  get readyState(): MediaStreamTrackState {
    return this.ended || this.stopped ? 'ended' : 'live'
  }

  getSettings(): MediaTrackSettings {
    return this.settings
  }

  stop(): void {
    this.stopped = true
  }

  private readonly endedListeners: (() => void)[] = []
  private ended = false

  addEventListener(type: string, listener: () => void): void {
    if (type === 'ended') {
      this.endedListeners.push(listener)
    }
  }

  end(): void {
    this.ended = true
    for (const listener of this.endedListeners.splice(0)) {
      listener()
    }
  }
}

class FakeMediaStream {
  private readonly tracks: FakeTrack[]

  constructor(tracks: FakeTrack[] = []) {
    this.tracks = [...tracks]
  }

  getVideoTracks(): FakeTrack[] {
    return this.tracks.filter(({ kind }) => kind === 'video')
  }

  getAudioTracks(): FakeTrack[] {
    return this.tracks.filter(({ kind }) => kind === 'audio')
  }

  getTracks(): FakeTrack[] {
    return [...this.tracks]
  }

  addTrack(track: FakeTrack): void {
    this.tracks.push(track)
  }

  removeTrack(track: FakeTrack): void {
    this.tracks.splice(this.tracks.indexOf(track), 1)
  }
}

type WorkerMessage = {
  type?: string
  track?: FakeTrack
  videoStream?: FakeReadable
  audioStream?: FakeReadable
  skipSilence?: boolean
  rendition?: number
  wanted?: boolean
}

type FakeReadable = { track: FakeTrack }

class FakeWorker {
  readonly messages: WorkerMessage[] = []
  onmessage?: (event: { data: unknown }) => void
  private terminated = false

  postMessage(message: WorkerMessage): void {
    this.messages.push(message)
  }

  terminate(): void {
    this.terminated = true
  }

  /// Posts the first chunk of a rendition, a key frame that carries its codec.
  outputKeyFrame(rendition: number, codec: string): void {
    const chunk = { type: 'key', timestamp: 0, duration: null, byteLength: 1, copyTo: () => {} }
    this.onmessage?.({ data: { chunk, metadata: { decoderConfig: { codec } }, rendition } })
  }

  encodes(track: FakeTrack): boolean {
    return (
      !this.terminated &&
      !this.messages.some(({ type }) => type === 'stop') &&
      this.messages.some((message) => (message.videoStream ?? message.audioStream)?.track === track)
    )
  }
}

class FakeMediaSource {
  removal: Promise<void> = Promise.resolve()

  /// The calls that put a video in the catalog, in order.
  readonly videoCalls: unknown[][] = []

  addRendition(name: string): string {
    return name
  }

  configureVideo(codec: string): void {
    this.videoCalls.push(['configure', codec])
  }

  configureRendition(rendition: string, codec: string): void {
    this.videoCalls.push(['configure', rendition, codec])
  }

  pushVideo(): void {
    this.videoCalls.push(['push'])
  }

  pushRenditionVideo(rendition: string): void {
    this.videoCalls.push(['push', rendition])
  }

  removeTrack(): Promise<void> {
    return this.removal
  }
}

class FakeMediaBroadcast {
  readonly sources: FakeMediaSource[] = []
  declaring: Promise<void> = Promise.resolve()
  private readonly declared = Promise.withResolvers<void>()
  readonly declareCalled = this.declared.promise
  namespace: string[] = []
  publishTrackFailure: Error | undefined
  readonly publishedTracks: FakePublishedTrack[] = []

  readonly eventTimelines: [string, string, number | undefined, number | undefined][] = []

  async announce(): Promise<void> {}

  async offerChat(): Promise<void> {}

  closes = 0
  onClose?: () => void

  async close(): Promise<void> {
    this.onClose?.()
    this.closes += 1
  }

  async offerEventTimeline(name: string, eventType: string, priority?: number, retentionMs?: number): Promise<void> {
    this.eventTimelines.push([name, eventType, priority, retentionMs])
  }

  declareTracks(): Promise<void> {
    this.declared.resolve()
    return this.declaring
  }

  onDemandChange: (trackName: string, wanted: boolean) => void = () => {}
  readonly addedSources: unknown[][] = []

  addSource(...args: unknown[]): FakeMediaSource {
    this.addedSources.push(args)
    this.onDemandChange = args.at(-1) as (trackName: string, wanted: boolean) => void
    const source = new FakeMediaSource()
    this.sources.push(source)
    return source
  }

  async publishTrack(
    name: string,
    retentionMs?: number,
    publish?: boolean,
    datagram?: boolean,
    priority?: number
  ): Promise<FakeTrackWriter> {
    if (this.publishTrackFailure) {
      throw this.publishTrackFailure
    }
    const writer = new FakeTrackWriter()
    this.publishedTracks.push({
      namespace: [...this.namespace],
      track: name,
      options: { priority, retentionMs },
      publish,
      datagram,
      writer
    })
    return writer
  }
}

export type FakeTrackWrite = { payload: string; newGroup: boolean }

export class FakeTrackWriter {
  readonly writes: FakeTrackWrite[] = []
  ends = 0

  async end(): Promise<void> {
    this.ends += 1
  }

  async write(payload: Uint8Array, newGroup: boolean, _locHeader: unknown): Promise<undefined> {
    this.writes.push({ payload: new TextDecoder().decode(payload), newGroup })
    return undefined
  }
}

export type FakePublishedTrack = {
  namespace: string[]
  track: string
  options: PublishTrackOptions
  publish?: boolean
  datagram?: boolean
  writer: FakeTrackWriter
}

export class FakeCaptureEnvironment {
  readonly workers: FakeWorker[] = []
  readonly capturedTracks: FakeTrack[] = []
  readonly broadcast = new FakeMediaBroadcast()
  get publishedTracks(): FakePublishedTrack[] {
    return this.broadcast.publishedTracks
  }
  get publishTrackFailure(): Error | undefined {
    return this.broadcast.publishTrackFailure
  }
  set publishTrackFailure(failure: Error | undefined) {
    this.broadcast.publishTrackFailure = failure
  }
  readonly session = {
    broadcast: (namespace: string[]) => {
      this.broadcast.namespace = namespace
      return this.broadcast
    },
    publishTrack: async (namespace: string[], track: string, options: PublishTrackOptions = {}) => {
      if (this.publishTrackFailure) {
        throw this.publishTrackFailure
      }
      const writer = new FakeTrackWriter()
      this.broadcast.publishedTracks.push({ namespace: [...namespace], track, options, writer })
      return writer
    }
  } as unknown as MoqSession
  private readonly originals = new Map<string, PropertyDescriptor | undefined>()

  static install(): FakeCaptureEnvironment {
    const environment = new FakeCaptureEnvironment()
    const fakes = environment.fakeGlobals()
    for (const name of FAKED_GLOBALS) {
      environment.originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
      Object.defineProperty(globalThis, name, { value: fakes[name], configurable: true, writable: true })
    }
    return environment
  }

  uninstall(): void {
    for (const [name, descriptor] of this.originals) {
      if (descriptor) {
        Object.defineProperty(globalThis, name, descriptor)
      } else {
        Reflect.deleteProperty(globalThis, name)
      }
    }
  }

  encoders(track: FakeTrack): FakeWorker[] {
    return this.workers.filter((worker) => worker.encodes(track))
  }

  private fakeGlobals(): Record<(typeof FAKED_GLOBALS)[number], unknown> {
    const environment = this
    return {
      MediaStream: FakeMediaStream,
      MediaStreamTrack: FakeTrack,
      MediaStreamTrackProcessor: function (this: FakeReadable & { readable: FakeReadable }, { track }: FakeReadable) {
        this.readable = { track }
      },
      Worker: class extends FakeWorker {
        constructor() {
          super()
          environment.workers.push(this)
        }
      },
      navigator: {
        mediaDevices: {
          getUserMedia: async (constraints: MediaStreamConstraints) => {
            const tracks = (['video', 'audio'] as const)
              .filter((kind) => constraints[kind] !== undefined)
              .map((kind) => new FakeTrack(kind))
            environment.capturedTracks.push(...tracks)
            return new FakeMediaStream(tracks)
          }
        }
      }
    }
  }
}
