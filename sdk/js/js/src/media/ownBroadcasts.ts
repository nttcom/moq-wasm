import type { MoqSession } from '../core/session'

/// Kept after the broadcast closes, since the session's watch may hear of the
/// namespace only after that.
const announced = new WeakMap<MoqSession, Set<string>>()

export function noteOwnBroadcast(session: MoqSession, namespace: string[]): void {
  const namespaces = announced.get(session) ?? new Set<string>()
  namespaces.add(key(namespace))
  announced.set(session, namespaces)
}

export function isOwnBroadcast(session: MoqSession, namespace: string[]): boolean {
  return announced.get(session)?.has(key(namespace)) ?? false
}

function key(namespace: string[]): string {
  return JSON.stringify(namespace)
}
