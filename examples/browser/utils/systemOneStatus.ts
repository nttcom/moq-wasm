import type { MoqSession } from 'moq-wasm'
import { latestObjects } from './latestObjects'
import { warnUnlessSessionClosed } from './sessionClosed'
import { type SystemOneState, parseSystemOneStatus } from './systemOneWire'
import { t } from './i18n'

const STATUS_TRACK = 'status'

export class SystemOneStatusView {
  private state: SystemOneState = 'ready'
  private sinceMs = 0
  private ticker: ReturnType<typeof setInterval> | undefined

  constructor(private readonly element: HTMLElement) {
    this.render()
  }

  /// The bot writes one status object per group, so the current group holds the latest.
  async follow(session: MoqSession, botNamespace: string[]): Promise<void> {
    const subscription = await session.subscribeCurrentGroup(botNamespace, STATUS_TRACK)
    void subscription.done.then(() => this.reset())
    void (async () => {
      for await (const { objectPayload } of latestObjects(subscription)) {
        const status = parseSystemOneStatus(objectPayload)
        if (status) {
          this.show(status.state, status.since)
        }
      }
    })().catch((error: unknown) => warnUnlessSessionClosed('[systemOneStatus] status read ended', error))
  }

  reset(): void {
    this.show('ready', 0)
  }

  private show(state: SystemOneState, sinceMs: number): void {
    this.state = state
    this.sinceMs = sinceMs
    clearInterval(this.ticker)
    this.ticker = state === 'ready' ? undefined : setInterval(() => this.render(), 1_000)
    this.render()
  }

  private render(): void {
    const elapsedSeconds = Math.max(0, Math.round((Date.now() - this.sinceMs) / 1_000))
    this.element.style.display = this.state === 'ready' ? 'none' : ''
    this.element.textContent =
      this.state === 'starting'
        ? t(`d1-2B 起動中（${elapsedSeconds} 秒）`, `d1-2B starting (${elapsedSeconds} s)`)
        : this.state === 'slow'
          ? t(`d1-2B 応答待ち（${elapsedSeconds} 秒）`, `Waiting for d1-2B (${elapsedSeconds} s)`)
          : ''
  }
}
