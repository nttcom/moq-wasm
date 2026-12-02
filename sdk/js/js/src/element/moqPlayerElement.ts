import { sdkLog } from '../core/log'
import { type MoqConnectOptions, MoqSession } from '../core/session'
import { PlayerControls } from '../media/controls/playerControls'
import { getErrorMessage } from '../media/internal/status'
import { LivePlayer, type LiveTracks } from '../media/player/livePlayer'
import type { Packaging } from '../media/player/trackContext'

const TARGET = 'moq-wasm::element::moq_player'

/// What the element plays; `source` is the `session` property or the `src` URL.
type Target = {
  source: MoqSession | string
  namespace: string[]
  token: MoqConnectOptions['token']
  tracks: LiveTracks | undefined
}

/// `ownedSession` is the session the element opened from `src`, which it closes;
/// `sessionEnded` records that it ended, so the next restart opens a new one.
type Watch = {
  target: Target
  player: LivePlayer
  ownedSession: MoqSession | undefined
  sessionEnded?: boolean
}

/// Custom element `<moq-player src="..." namespace="..." token="..." controls packaging="loc|cmaf">`
/// wrapping `LivePlayer`. Plays while connected with `namespace` + (`src` or `session`), restarts when
/// `src`, `session`, `namespace`, `token`, or `tracks` changes, and emits `statechange`, `liveframe`, and `error` (`ErrorEvent`).
/// Moving it to another parent within one task keeps it playing.
export class MoqPlayerElement extends HTMLElement {
  static readonly observedAttributes = ['src', 'namespace', 'token', 'controls', 'packaging']

  private tokenProperty: MoqConnectOptions['token']
  private sessionProperty: MoqSession | undefined
  private tracksProperty: LiveTracks | undefined
  private watch: Watch | undefined
  private controlsPart: PlayerControls | undefined
  private work: Promise<void> = Promise.resolve()
  private restartQueued = false

  /// The `token` attribute, unless a token or a function that returns one was set
  /// here; the function is called before each CLIENT_SETUP.
  get token(): MoqConnectOptions['token'] {
    return this.tokenProperty ?? this.getAttribute('token') ?? undefined
  }

  set token(value: MoqConnectOptions['token']) {
    this.tokenProperty = value
    this.queueRestart()
  }

  /// A session the page opened, played on instead of connecting to `src`; the
  /// element never closes it.
  get session(): MoqSession | undefined {
    return this.sessionProperty
  }

  set session(value: MoqSession | undefined) {
    this.sessionProperty = value
    this.queueRestart()
  }

  /// The tracks to play instead of those the catalog lists, as in `LivePlayer.start`.
  get tracks(): LiveTracks | undefined {
    return this.tracksProperty
  }

  set tracks(value: LiveTracks | undefined) {
    this.tracksProperty = value
    this.queueRestart()
  }

  /// The `LivePlayer` while it plays, `undefined` otherwise.
  get player(): LivePlayer | undefined {
    return this.watch?.player
  }

  connectedCallback(): void {
    this.queueRestart()
  }

  disconnectedCallback(): void {
    this.queueRestart()
  }

  attributeChangedCallback(name: string, oldValue: string | null, newValue: string | null): void {
    // A source attribute set to the same value still restarts, so a session that ended opens a
    // new one; `restart` keeps the playing session when the target did not change.
    if (oldValue === newValue && (name === 'controls' || name === 'packaging')) {
      return
    }
    if (name === 'controls') {
      this.showControls()
    } else if (name === 'packaging') {
      void this.watch?.player.setPackaging(this.packaging())
    } else {
      this.queueRestart()
    }
  }

  /// Changes made while it starts are applied once it settles, reading the
  /// attributes and properties as they are then.
  private queueRestart(): void {
    if (this.restartQueued) {
      return
    }
    this.restartQueued = true
    this.work = this.work.then(() => {
      this.restartQueued = false
      return this.restart()
    })
  }

  private async restart(): Promise<void> {
    const target = this.isConnected ? this.target() : undefined
    if (target && this.watch && !this.watch.sessionEnded && sameTarget(this.watch.target, target)) {
      return
    }
    await this.stop()
    if (!target) {
      return
    }
    const { source, namespace, token, tracks } = target
    const player = new LivePlayer({
      container: this,
      callbacks: {
        onStateChange: () => {
          this.controlsPart?.render()
          this.dispatchEvent(new Event('statechange'))
        },
        onLiveFrame: () => {
          this.controlsPart?.renderBuffer(player.stats())
          this.dispatchEvent(new Event('liveframe'))
        }
      }
    })
    let ownedSession: MoqSession | undefined
    try {
      const session = typeof source === 'string' ? (ownedSession = await MoqSession.connect(source, { token })) : source
      const owned = ownedSession
      if (owned) {
        void owned.closed.then(() => {
          if (this.watch?.ownedSession === owned) {
            this.watch.sessionEnded = true
          }
        })
      }
      this.watch = { target, player, ownedSession }
      this.showControls()
      await player.setPackaging(this.packaging())
      await player.start(session, namespace, tracks)
    } catch (error) {
      this.watch = undefined
      this.showControls()
      await player.dispose()
      ownedSession?.close()
      sdkLog(undefined, 'error', TARGET, 'moq-player failed to play', {
        url: typeof source === 'string' ? source : undefined,
        error
      })
      this.dispatchEvent(new ErrorEvent('error', { error, message: getErrorMessage(error) }))
    }
  }

  /// `undefined` without a `namespace`, or with neither `session` nor `src`.
  private target(): Target | undefined {
    const source = this.sessionProperty ?? (this.getAttribute('src') || undefined)
    const namespace = (this.getAttribute('namespace') ?? '').split('/').filter((part) => part.length > 0)
    if (!source || namespace.length === 0) {
      return undefined
    }
    return { source, namespace, token: this.token, tracks: this.tracksProperty }
  }

  private async stop(): Promise<void> {
    const watch = this.watch
    if (!watch) {
      return
    }
    this.watch = undefined
    this.showControls()
    await watch.player.dispose()
    watch.ownedSession?.close()
  }

  private packaging(): Packaging {
    return this.getAttribute('packaging') === 'cmaf' ? 'cmaf' : 'loc'
  }

  private showControls(): void {
    const player = this.watch?.player
    const shown = player !== undefined && this.hasAttribute('controls')
    if (shown === (this.controlsPart !== undefined)) {
      return
    }
    if (player && shown) {
      this.controlsPart = new PlayerControls(this, player, () => {})
      this.controlsPart.render()
    } else {
      this.controlsPart?.dispose()
      this.controlsPart = undefined
    }
  }
}

function sameTarget(a: Target, b: Target): boolean {
  return (
    a.source === b.source &&
    a.namespace.join('/') === b.namespace.join('/') &&
    a.token === b.token &&
    a.tracks === b.tracks
  )
}
