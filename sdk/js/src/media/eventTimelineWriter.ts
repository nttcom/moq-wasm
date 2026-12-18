import type * as Moqt from '../../pkg/moqt'
import type { MoqSession } from '../core/session'
import type { EventTimelineOffer } from './localBroadcast'

/// A writer for an event timeline the broadcast offers in its catalog
/// (draft-ietf-moq-msf-02 §8).
export interface EventTimeline {
  /// Appends `data` as a record indexed by the current wall-clock time (`T`,
  /// in milliseconds, §8.2). The timeline opens one group with an empty
  /// record list (§8.4) and each record is one more object of that group, so
  /// a joining FETCH brings the records the track still keeps. Rejects when
  /// `data` is not a JSON value (`undefined`, `NaN`, functions, BigInt), when
  /// the track could not be published, and once the broadcast is closed;
  /// `undefined` object properties are omitted as `JSON.stringify` does.
  push(data: unknown): Promise<void>
}

export interface ChatTimeline extends EventTimeline {
  /// Appends `text` as a chat record, `{ "T": milliseconds, "data": { "text": text } }`.
  send(text: string): Promise<void>
}

export type EventTimelineSettings = Pick<EventTimelineOffer, 'priority' | 'retentionMs'>

export class EventTimelineWriter implements ChatTimeline {
  private readonly opened: Promise<Moqt.TrackWriter>
  private queue: Promise<void> = Promise.resolve()
  private closed = false

  constructor(
    private readonly session: Pick<MoqSession, 'publishTrack'>,
    private readonly namespace: string[],
    private readonly name: string,
    private readonly settings: EventTimelineSettings
  ) {
    this.opened = this.open()
    // Observed by each push; avoid an unhandled rejection for a writer that is never pushed to.
    this.opened.catch(() => {})
  }

  push(data: unknown): Promise<void> {
    if (this.closed) {
      return Promise.reject(new Error('the event timeline is closed'))
    }
    if (data === undefined) {
      return Promise.reject(new TypeError('event timeline record data must be a JSON value'))
    }
    let payload: Uint8Array
    try {
      payload = encode([{ T: Date.now(), data }])
    } catch (error) {
      return Promise.reject(error)
    }
    const write = this.queue.then(async () => {
      const writer = await this.opened
      await writer.write(payload, false, undefined)
    })
    this.queue = write.then(
      () => {},
      () => {}
    )
    return write
  }

  send(text: string): Promise<void> {
    return this.push({ text })
  }

  async close(): Promise<void> {
    this.closed = true
    await Promise.allSettled([this.opened, this.queue])
  }

  private async open(): Promise<Moqt.TrackWriter> {
    const writer = await this.session.publishTrack(this.namespace, this.name, {
      priority: this.settings.priority,
      retentionMs: this.settings.retentionMs
    })
    await writer.write(encode([]), true, undefined)
    return writer
  }
}

/// Encodes with `JSON.stringify`'s omission of `undefined` properties, but
/// rejects non-finite numbers and values JSON cannot carry (such as functions
/// and BigInt), as the Python SDK's encoder does.
function encode(records: unknown[]): Uint8Array {
  const json = JSON.stringify(records, (_key, value: unknown) => {
    if (
      typeof value === 'bigint' ||
      typeof value === 'function' ||
      typeof value === 'symbol' ||
      (typeof value === 'number' && !Number.isFinite(value))
    ) {
      throw new TypeError('event timeline records must be finite JSON values')
    }
    return value
  })
  return new TextEncoder().encode(json)
}
