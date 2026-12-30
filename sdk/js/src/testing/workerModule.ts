import { replaceGlobals } from './replaceGlobals'

type PostedMessage = { type?: string; captureTimestampMicros?: number }

export type WorkerModule = {
  messages: PostedMessage[]
  send(message: unknown): void
  restore(): void
}

export async function loadWorkerModule(
  moduleUrl: URL,
  label: string,
  globals: Record<string, unknown>
): Promise<WorkerModule> {
  const messages: PostedMessage[] = []
  let onmessage: ((event: MessageEvent) => void) | undefined
  const self = {
    postMessage: (message: PostedMessage) => messages.push(message),
    get onmessage() {
      return onmessage
    },
    set onmessage(handler: ((event: MessageEvent) => void) | undefined) {
      onmessage = handler
    }
  }
  const restore = replaceGlobals({ self, ...globals })
  await import(new URL(`${moduleUrl.href}?${label}`).href)
  return {
    messages,
    send: (message) => onmessage?.({ data: message } as MessageEvent),
    restore
  }
}
