import type { MoqSubscription, ReceivedObject } from 'moq-wasm'

type TranscriptSession = {
  readonly isOpen: boolean
  subscribe(namespace: string[], track: string): Promise<MoqSubscription>
}

/// Follows a transcript track, replacing the subscription it opened before.
export class TranscriptFollower {
  private current: MoqSubscription | undefined
  private generation = 0
  private work: Promise<void> = Promise.resolve()

  constructor(
    private readonly session: TranscriptSession,
    private readonly namespace: string[],
    private readonly track: string,
    private readonly onObject: (object: ReceivedObject) => void,
    private readonly onError: (error: unknown) => void
  ) {}

  follow(): void {
    const generation = ++this.generation
    this.work = this.work.then(() => this.replace(generation)).catch((error) => this.onError(error))
  }

  close(): Promise<void> {
    this.generation += 1
    this.work = this.work.then(() => this.stop()).catch((error) => this.onError(error))
    return this.work
  }

  private async replace(generation: number): Promise<void> {
    await this.stop()
    if (generation !== this.generation || !this.session.isOpen) {
      return
    }
    const subscription = await this.session.subscribe(this.namespace, this.track)
    if (generation !== this.generation || !this.session.isOpen) {
      await subscription.close().catch((error) => this.onError(error))
      return
    }
    this.current = subscription
    void this.read(subscription, generation)
  }

  private async stop(): Promise<void> {
    const current = this.current
    this.current = undefined
    await current?.close().catch((error) => this.onError(error))
  }

  private async read(subscription: MoqSubscription, generation: number): Promise<void> {
    let ended = false
    try {
      for await (const object of subscription) {
        if (generation !== this.generation) {
          return
        }
        this.onObject(object)
      }
      ended = true
    } catch (error) {
      if (generation === this.generation) {
        this.onError(error)
      }
    } finally {
      if (ended && generation === this.generation && this.current === subscription) {
        this.current = undefined
      }
    }
  }
}
