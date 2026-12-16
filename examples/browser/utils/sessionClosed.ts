import { SessionClosedError } from 'moq-wasm'

export function warnUnlessSessionClosed(message: string, error: unknown): void {
  if (!(error instanceof SessionClosedError)) {
    console.warn(message, error)
  }
}
