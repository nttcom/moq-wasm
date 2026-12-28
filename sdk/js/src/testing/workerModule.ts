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
  const descriptors = new Map<string, PropertyDescriptor | undefined>()
  const entries: [string, unknown][] = [['self', self], ...Object.entries(globals)]
  for (const [name, value] of entries) {
    descriptors.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true })
  }
  await import(new URL(`${moduleUrl.href}?${label}`).href)
  return {
    messages,
    send: (message) => onmessage?.({ data: message } as MessageEvent),
    restore: () => {
      for (const [name, descriptor] of descriptors) {
        if (descriptor) {
          Object.defineProperty(globalThis, name, descriptor)
        } else {
          Reflect.deleteProperty(globalThis, name)
        }
      }
    }
  }
}
