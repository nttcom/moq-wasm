import { sdkLog } from '../core/log'
import { type MoqSession, type MoqSubscription, SessionClosedError } from '../core/session'
import { isObject } from './internal/json'
import { PUBLISHER_RENDEZVOUS_MS, publisherAbsence } from './internal/publisherRendezvous'

const TARGET = 'moq-wasm::media::phone_call'
const STATE_TRACK_NAME = 'call'
const STATE_RETRY_MS = 500
const STATES = ['dialing', 'ringing', 'answered', 'ended'] as const

export type PhoneCallState = (typeof STATES)[number]

export type CallStateUpdate = { state: PhoneCallState; reason: string | undefined }

export class CallStates {
  private subscription: MoqSubscription | undefined
  private closed = false
  private seen = false

  constructor(
    private readonly session: MoqSession,
    private readonly namespace: string[],
    private readonly onUpdate: (update: CallStateUpdate) => void
  ) {}

  async run(): Promise<void> {
    while (!this.closed && this.session.isOpen) {
      try {
        this.subscription = await this.session.subscribeCurrentGroup(this.namespace, STATE_TRACK_NAME, {
          rendezvousTimeoutMs: PUBLISHER_RENDEZVOUS_MS
        })
      } catch (error) {
        const absence = publisherAbsence(error)
        if (absence === 'timedOut') {
          continue
        }
        if (!absence) {
          sdkLog(this.session, 'warn', TARGET, 'call state not subscribed', { error })
        }
        await new Promise((resolve) => setTimeout(resolve, STATE_RETRY_MS))
        continue
      }
      if (this.closed) {
        await this.close()
        return
      }
      try {
        for await (const object of this.subscription) {
          if (this.closed) {
            return
          }
          const update = parseState(new TextDecoder().decode(object.objectPayload))
          if (!update) {
            sdkLog(this.session, 'warn', TARGET, 'call state ignored')
            continue
          }
          this.seen = true
          this.onUpdate(update)
          if (update.state === 'ended') {
            return
          }
        }
      } catch (error) {
        if (!(error instanceof SessionClosedError)) {
          sdkLog(this.session, 'warn', TARGET, 'call state not read', { error })
        }
      }
      if (this.seen) {
        break
      }
    }
    if (!this.closed) {
      this.onUpdate({ state: 'ended', reason: 'gateway' })
    }
  }

  async close(): Promise<void> {
    this.closed = true
    await this.subscription?.close().catch((error: unknown) => {
      sdkLog(this.session, 'warn', TARGET, 'call state not unsubscribed', { error })
    })
  }
}

export function parseState(text: string): CallStateUpdate | undefined {
  let value: unknown
  try {
    value = JSON.parse(text)
  } catch {
    return undefined
  }
  if (!isObject(value)) {
    return undefined
  }
  const { state, reason } = value
  if (typeof state !== 'string' || !(STATES as readonly string[]).includes(state)) {
    return undefined
  }
  return { state: state as PhoneCallState, reason: typeof reason === 'string' ? reason : undefined }
}
