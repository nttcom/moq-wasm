import { MoqSession, type MoqNamespaceWatch } from 'moq-wasm'
import {
  BroadcastCatalog,
  LivePlayer,
  PlaybackGroup,
  extractCatalogTracks,
  parseCatalog,
  readRecordedEvents,
  type RecordedEvent
} from 'moq-wasm/media'
import { type Recording, RecorderError, openRecording } from 'moq-wasm/recording'

import { ApiError, api, describeError } from './api'

const TOKEN_TTL_SECONDS = 300
const RENDER_INTERVAL_MS = 250
const AUTO_START_MAX_WAIT_MS = 8_000
const RECORDING_END_SLACK_US = 1_000_000

type SourceState = 'loading' | 'ready' | 'empty' | 'failed'

type Source = {
  key: string
  namespace: string[]
  catalog: BroadcastCatalog
  container: HTMLDivElement
  player?: LivePlayer
  state: SourceState
}

type Tile = {
  key: string
  participant: string
  content: string
  sources: Source[]
}

export type PlayerPhase = 'opening' | 'loading' | 'paused' | 'buffering' | 'playing' | 'finished' | 'empty' | 'error'

export type SourceSnapshot = {
  key: string
  container: HTMLElement
}

export type TileSnapshot = {
  key: string
  participant: string
  content: string
  hidden: boolean
  caption: string
  state: string
  sources: SourceSnapshot[]
}

export type PlayerSnapshot = {
  phase: PlayerPhase
  error: string | null
  range: { startMicros: number; endMicros: number } | undefined
  positionMicros: number | undefined
  paused: boolean
  tiles: TileSnapshot[]
}

export const EMPTY_SNAPSHOT: PlayerSnapshot = {
  phase: 'opening',
  error: null,
  range: undefined,
  positionMicros: undefined,
  paused: true,
  tiles: []
}

type Options = {
  appId: string
  relayUrl: string | null
  recordingId: string
  startMs: number | null
  onChange: (snapshot: PlayerSnapshot) => void
}

export class RecordingPlayback {
  private readonly appId: string
  private readonly relayUrl: string | null
  private readonly recordingId: string
  private readonly onChange: (snapshot: PlayerSnapshot) => void
  private startMs: number | null
  private closed = false
  private released = false
  private emitting = false
  private session: MoqSession | undefined
  private recording: Recording | undefined
  private group: PlaybackGroup | undefined
  private watch: MoqNamespaceWatch | undefined
  private audioContext: AudioContext | undefined
  private readonly catalogs = new Map<string, BroadcastCatalog>()
  private readonly sources = new Map<string, Source>()
  private readonly tiles = new Map<string, Tile>()
  private events: RecordedEvent[] = []
  private started = false
  private error: string | null = null
  private deadline = 0
  private timer: number | undefined

  constructor(options: Options) {
    this.appId = options.appId
    this.relayUrl = options.relayUrl
    this.recordingId = options.recordingId
    this.startMs = options.startMs
    this.onChange = options.onChange
  }

  async open(): Promise<void> {
    this.timer = window.setInterval(() => this.emit(), RENDER_INTERVAL_MS)
    this.emit()
    if (!this.relayUrl) {
      this.fail('録画を再生する relay の URL が設定されていません。')
      return
    }
    if (!('WebTransport' in window)) {
      this.fail('このブラウザは WebTransport に対応していないため、録画を再生できません。')
      return
    }
    try {
      this.audioContext = new AudioContext()
      void this.audioContext.resume().catch(() => undefined)
    } catch {
      this.audioContext = undefined
    }
    let tokenError: string | null = null
    let stage: 'connect' | 'open' | 'watch' = 'connect'
    try {
      const token = async () => {
        try {
          return (await api.issueToken(this.appId, { subscribe: '', ttlSeconds: TOKEN_TTL_SECONDS })).token
        } catch (caught) {
          tokenError = describeError(caught)
          throw caught
        }
      }
      const session = await MoqSession.connect(this.relayUrl, { token })
      if (!this.isActive()) {
        session.close()
        return
      }
      this.session = session
      void session.closed.then((info) => {
        if (this.isActive() && this.error === null) {
          this.fail(`relay との接続が切れました。${info.reason ? `（${info.reason}）` : ''}`)
        }
      })
      stage = 'open'
      const recording = await openRecording(session, '/api', this.appId, this.recordingId)
      if (!this.isActive()) {
        recording.close()
        return
      }
      this.recording = recording
      void recording.closed.then((error) => {
        if (this.isActive() && this.error === null && error) {
          this.fail(describeReplayError(error))
        }
      })
      stage = 'watch'
      const watch = await session.watchNamespaces(recording.prefix)
      if (!this.isActive()) {
        void watch.close().catch(() => undefined)
        return
      }
      this.watch = watch
      const group = new PlaybackGroup({ onStateChange: () => this.emit() })
      group.pause()
      this.group = group
      this.deadline = Date.now() + AUTO_START_MAX_WAIT_MS
      void this.consumeWatch(watch)
      this.emit()
    } catch (error) {
      if (!this.isActive()) return
      if (tokenError !== null) {
        this.fail(`再生用のトークンを発行できませんでした。${tokenError}`)
      } else if (error instanceof RecorderError) {
        this.fail(describeReplayError(error))
      } else if (stage === 'connect') {
        this.fail(`relay に接続できませんでした。${errorDetail(error)}`)
      } else if (stage === 'open') {
        this.fail(`録画を開けませんでした。${errorDetail(error)}`)
      } else {
        this.fail(`録画のストリームを確認できませんでした。${errorDetail(error)}`)
      }
    }
  }

  close(): void {
    if (this.closed) return
    this.closed = true
    this.release()
  }

  togglePlay(): void {
    const group = this.group
    if (!group || !group.state.range || this.error !== null) return
    void this.audioContext?.resume().catch(() => undefined)
    if (!group.state.paused) {
      group.pause()
    } else if (!this.started) {
      this.maybeStart(true)
    } else {
      group.play()
    }
    this.emit()
  }

  seekFromStart(seconds: number): void {
    const span = this.group?.state.range
    if (!span) return
    void this.audioContext?.resume().catch(() => undefined)
    this.seekToMicros(span.startMicros + seconds * 1_000_000)
  }

  seekToMs(startMs: number): void {
    this.seekToMicros(startMs * 1000)
  }

  private isActive(): boolean {
    return !this.closed && !this.released
  }

  private seekToMicros(targetMicros: number): void {
    if (!this.started) {
      this.startMs = targetMicros / 1000
      return
    }
    const group = this.group
    const span = group?.state.range
    if (!group || !span || this.error !== null) return
    group.seek(clamp(targetMicros, span.startMicros, span.endMicros))
    this.emit()
  }

  private maybeStart(force = false): void {
    if (this.started || this.error !== null || !this.group) return
    const span = this.group.state.range
    if (!span) return
    if (!force) {
      const settled = [...this.sources.values()].every((source) => this.sourceSettled(source))
      if (!settled && Date.now() < this.deadline) return
    }
    this.started = true
    void this.audioContext?.resume().catch(() => undefined)
    const target =
      this.startMs === null ? span.startMicros : clamp(this.startMs * 1000, span.startMicros, span.endMicros)
    this.group.seek(target)
    this.group.play()
  }

  private sourceSettled(source: Source): boolean {
    if (source.state === 'empty' || sourceFailed(source)) return true
    const player = source.player
    if (!player) return false
    return player.state.seek.seekable
  }

  private async consumeWatch(watch: MoqNamespaceWatch): Promise<void> {
    try {
      for await (const event of watch) {
        if (!this.isActive()) return
        if (event.kind !== 'announced') continue
        void this.addSource(event.namespace).catch(() => {
          if (this.isActive()) this.fail('録画のストリームを確認できませんでした。')
        })
      }
      if (this.isActive() && this.error === null && this.session?.isOpen) {
        this.fail('録画のストリームが終了しました。')
      }
    } catch (error) {
      if (this.isActive() && this.error === null) {
        this.fail(`録画のストリームを確認できませんでした。${errorDetail(error)}`)
      }
    }
  }

  private async addSource(namespace: string[]): Promise<void> {
    const session = this.session
    const recording = this.recording
    if (!this.isActive() || !session || !recording) return
    const key = namespace.join('/')
    if (this.sources.has(key)) return
    const rest = namespace.slice(recording.prefix.length)
    const participant = rest.slice(0, -2).join('/')
    const content = rest.at(-2) ?? ''
    const catalog = new BroadcastCatalog(session, namespace)
    this.catalogs.set(key, catalog)
    const container = document.createElement('div')
    container.className = 'recording-source absolute inset-0 overflow-hidden'
    container.hidden = true
    const source: Source = { key, namespace, catalog, container, state: 'loading' }
    this.sources.set(key, source)
    const tile = this.tileFor(participant, content)
    tile.sources.push(source)
    this.emit()

    let media: boolean
    try {
      media = await listsMedia(catalog)
    } catch {
      if (!this.isActive()) return
      source.state = 'failed'
      this.catalogs.delete(key)
      void catalog.close().catch(() => undefined)
      this.emit()
      return
    }
    if (!this.isActive()) return
    if (media) {
      try {
        const player = new LivePlayer({
          container,
          audioContext: this.audioContext,
          callbacks: {
            onStateChange: () => this.emit()
          }
        })
        source.player = player
        source.state = 'ready'
        this.group?.add(player)
        await player.start(session, namespace, catalog)
      } catch {
        if (!this.isActive()) return
        if (source.player) {
          this.group?.remove(source.player)
          void source.player.dispose().catch(() => undefined)
          source.player = undefined
        }
        source.state = 'failed'
        this.emit()
        return
      }
      if (!this.isActive()) return
    } else {
      source.state = 'empty'
    }
    this.emit()
    const events = await readRecordedEvents(catalog, participant).catch(() => [])
    if (!this.isActive() || events.length === 0) return
    this.events = [...this.events, ...events]
    this.group?.addEvents(events)
    this.emit()
  }

  private tileFor(participant: string, content: string): Tile {
    const key = `${participant}/${content}`
    const existing = this.tiles.get(key)
    if (existing) return existing
    const tile: Tile = { key, participant, content, sources: [] }
    this.tiles.set(key, tile)
    return tile
  }

  private emit(): void {
    if (this.closed || this.emitting) return
    this.emitting = true
    try {
      this.maybeStart()
      this.onChange(this.buildSnapshot())
    } finally {
      this.emitting = false
    }
  }

  private buildSnapshot(): PlayerSnapshot {
    if (this.error !== null) {
      return {
        phase: 'error',
        error: this.error,
        range: undefined,
        positionMicros: undefined,
        paused: true,
        tiles: []
      }
    }
    const state = this.group?.state
    const span = state?.range
    const positionMicros = state?.positionMicros
    const at = positionMicros ?? span?.startMicros
    const shownEvents =
      this.group && this.events.length > 0
        ? this.group.shownEvents(this.events, at)
        : { events: [], captions: new Map<string, RecordedEvent>() }
    const shown: Source[] = []
    const tiles: TileSnapshot[] = [...this.tiles.values()]
      .sort((left, right) => left.key.localeCompare(right.key))
      .map((tile) => {
        const source =
          at === undefined || !span
            ? undefined
            : tile.sources.find((candidate) => covers(candidate, at, span.endMicros))
        for (const candidate of tile.sources) {
          candidate.container.hidden = candidate !== source
        }
        if (source) shown.push(source)
        const failed = tile.sources.find((candidate) => sourceFailed(candidate))
        const loading = tile.sources.some(
          (candidate) =>
            candidate.state === 'loading' ||
            (candidate.state === 'ready' &&
              candidate.player !== undefined &&
              !candidate.player.state.seek.seekable &&
              !sourceFailed(candidate))
        )
        const empty = tile.sources.some((candidate) => candidate.state === 'empty')
        let tileState = ''
        if (source) {
          tileState = source.player?.state.playbackStatus.state === 'error' ? '再生できません' : ''
        } else if (failed) {
          tileState = '再生できません'
        } else if (loading) {
          tileState = '読み込み中'
        } else if (empty) {
          tileState = '映像がありません'
        } else {
          tileState = 'この時刻の録画はありません'
        }
        const utterance = tile.content === 'camera' ? shownEvents.captions.get(tile.participant) : undefined
        return {
          key: tile.key,
          participant: tile.participant,
          content: tile.content,
          hidden: !source && tile.content !== 'camera',
          caption: utterance?.text ?? '',
          state: tileState,
          sources: tile.sources.map((candidate) => ({ key: candidate.key, container: candidate.container }))
        }
      })
    const paused = state?.paused ?? true
    const ended = state?.ended ?? false
    const buffering = !paused && shown.some((source) => source.player?.state.stalled === true)
    const allSettled = [...this.sources.values()].every((source) => this.sourceSettled(source))
    const pastDeadline = this.deadline > 0 && Date.now() >= this.deadline
    let phase: PlayerPhase
    if (span && this.started) {
      if (ended) {
        phase = 'finished'
      } else if (paused) {
        phase = 'paused'
      } else if (buffering) {
        phase = 'buffering'
      } else {
        phase = 'playing'
      }
    } else if (!span && allSettled && pastDeadline) {
      if ([...this.sources.values()].some((source) => sourceFailed(source))) {
        return {
          phase: 'error',
          error: '録画を読み込めませんでした。',
          range: undefined,
          positionMicros: undefined,
          paused: true,
          tiles
        }
      }
      phase = 'empty'
    } else {
      phase = this.group ? 'loading' : 'opening'
    }
    return {
      phase,
      error: null,
      range: span,
      positionMicros,
      paused,
      tiles
    }
  }

  private fail(message: string): void {
    if (this.closed || this.error !== null) return
    this.error = message
    this.release()
    this.emit()
  }

  private release(): void {
    if (this.released) return
    this.released = true
    if (this.timer !== undefined) {
      clearInterval(this.timer)
      this.timer = undefined
    }
    const watch = this.watch
    this.watch = undefined
    void watch?.close().catch(() => undefined)
    const group = this.group
    const sources = [...this.sources.values()]
    const catalogs = [...this.catalogs.values()]
    this.catalogs.clear()
    group?.pause()
    for (const source of sources) {
      if (!source.player) continue
      group?.remove(source.player)
    }
    this.recording?.close()
    this.recording = undefined
    this.session?.close()
    this.session = undefined
    for (const source of sources) {
      void source.player?.dispose().catch(() => undefined)
    }
    for (const catalog of catalogs) {
      void catalog.close().catch(() => undefined)
    }
    const audioContext = this.audioContext
    this.audioContext = undefined
    if (audioContext) {
      void audioContext.close().catch(() => undefined)
    }
  }
}

async function listsMedia(catalog: BroadcastCatalog): Promise<boolean> {
  const { promise, resolve, reject } = Promise.withResolvers<string>()
  const unlisten = catalog.listen({
    onCatalog: resolve,
    onPublisherAbsent: () => reject(new Error(`${catalog.namespace.join('/')} has no catalog`)),
    onClosed: () => reject(new Error(`${catalog.namespace.join('/')} catalog closed`))
  })
  try {
    const [, text] = await Promise.all([catalog.start(), promise])
    const document = parseCatalog(text)
    return extractCatalogTracks(document, 'video').length + extractCatalogTracks(document, 'audio').length > 0
  } finally {
    unlisten()
  }
}

function sourceFailed(source: Source): boolean {
  if (source.state === 'failed') return true
  const player = source.player
  if (!player) return false
  const { catalogStatus, mediaTimelineStatus } = player.state
  return catalogStatus.state === 'error' || mediaTimelineStatus.state === 'error'
}

function covers(source: Source, at: number, endMicros: number): boolean {
  const player = source.player
  if (!player) return false
  const { seekable, replayableStartSeconds, liveEdgeSeconds } = player.state.seek
  const sourceEndMicros = liveEdgeSeconds * 1_000_000
  return (
    seekable &&
    at >= replayableStartSeconds * 1_000_000 &&
    (at <= sourceEndMicros || sourceEndMicros >= endMicros - RECORDING_END_SLACK_US)
  )
}

function describeReplayError(error: unknown): string {
  if (error instanceof RecorderError) {
    return describeError(new ApiError(error.status, error.message))
  }
  return `録画を再生できませんでした。${errorDetail(error)}`
}

function errorDetail(error: unknown): string {
  const message = error instanceof Error ? error.message : String(error)
  return message ? `（${message}）` : ''
}

function clamp(value: number, min: number, max: number): number {
  return Math.min(Math.max(value, min), max)
}
