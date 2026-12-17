import { type MoqNamespaceWatch, type MoqSession, SessionClosedError } from '../../core/session'
import { sdkLog } from '../../core/log'
import { botTypeOf } from '../bots'
import { isOwnBroadcast } from '../ownBroadcasts'
import { callPage } from './callPage'
import { getErrorMessage } from './status'

const TARGET = 'moq-wasm::media::watch_broadcasts'

export type FollowNamespacesOptions<B> = {
  filter?: (namespace: string[]) => boolean
  onBotChange?(botType: string, present: boolean): void
  play(namespace: string[]): B
  onAdd(broadcast: B): void
  onRemove(broadcast: B): void
}

export async function followNamespaces<B extends { dispose(): Promise<void> }>(
  session: MoqSession,
  prefix: string[],
  watch: MoqNamespaceWatch,
  broadcasts: Map<string, B>,
  options: FollowNamespacesOptions<B>,
  closed: () => boolean
): Promise<void> {
  const { filter, onBotChange, play, onAdd, onRemove } = options
  const remove = async (namespace: string[], key: string) => {
    const broadcast = broadcasts.get(key)
    if (!broadcast) {
      return
    }
    broadcasts.delete(key)
    try {
      await broadcast.dispose()
    } catch (error) {
      sdkLog(session, 'error', TARGET, 'disposing of a broadcast failed', {
        track_namespace: namespace.join('/'),
        error: getErrorMessage(error)
      })
    }
    if (!closed()) {
      callPage(() => onRemove(broadcast))
    }
  }
  const add = (namespace: string[], key: string) => {
    let broadcast: B
    try {
      broadcast = play(namespace)
    } catch (error) {
      sdkLog(session, 'error', TARGET, 'playing a broadcast failed', {
        track_namespace: namespace.join('/'),
        error: getErrorMessage(error)
      })
      return
    }
    broadcasts.set(key, broadcast)
    callPage(() => onAdd(broadcast))
  }
  try {
    for await (const { kind, namespace } of watch) {
      if (closed()) {
        return
      }
      const botType = botTypeOf(prefix, namespace)
      if (botType !== undefined && onBotChange) {
        callPage(() => onBotChange(botType, kind === 'announced'))
      }
      const key = JSON.stringify(namespace)
      await remove(namespace, key)
      if (closed()) {
        return
      }
      if (kind !== 'announced' || isOwnBroadcast(session, namespace)) {
        continue
      }
      if (filter && !callPage(() => filter(namespace))) {
        continue
      }
      if (closed()) {
        return
      }
      add(namespace, key)
    }
  } catch (error) {
    if (!(error instanceof SessionClosedError)) {
      sdkLog(session, 'error', TARGET, 'watching broadcasts failed', { error: getErrorMessage(error) })
    }
  }
}
