import { MoqSession } from 'moq-wasm'
import {
  BroadcastCatalog,
  LivePlayer,
  PlaybackGroup,
  type PlaybackGroupState,
  type RecordedEvent,
  readRecordedEvents
} from 'moq-wasm/media'

/// The first object of each of `tracks` in `namespace`, parsed as JSON, in `tracks` order. Reads them as a
/// player joins a live broadcast: SUBSCRIBE_NAMESPACE on `prefix` until it announces `namespace`, then
/// SUBSCRIBE with a joining FETCH per track.
export async function readReplay(
  relay: string,
  prefix: string[],
  namespace: string[],
  tracks: string[]
): Promise<any[]> {
  const session = await MoqSession.connect(relay)
  try {
    const watch = await session.watchNamespaces(prefix)
    let announced = false
    for await (const event of watch) {
      if (event.kind === 'announced' && event.namespace.join('/') === namespace.join('/')) {
        announced = true
        break
      }
    }
    await watch.close()
    if (!announced) {
      throw new Error(`${namespace.join('/')} was not announced under ${prefix.join('/')}`)
    }
    const firstDocument = async (track: string) => {
      const subscription = await session.subscribeCurrentGroup(namespace, track)
      try {
        for await (const object of subscription) {
          return JSON.parse(new TextDecoder().decode(object.objectPayload))
        }
        throw new Error(`${track} ended without an object`)
      } finally {
        await subscription.close()
      }
    }
    const documents = []
    for (const track of tracks) {
      documents.push(await firstDocument(track))
    }
    return documents
  } finally {
    session.close()
  }
}

/// The namespaces SUBSCRIBE_NAMESPACE on `prefix` announces within `waitMs`.
export async function announcedNamespaces(relay: string, prefix: string[], waitMs: number): Promise<string[]> {
  const session = await MoqSession.connect(relay)
  try {
    const watch = await session.watchNamespaces(prefix)
    const namespaces: string[] = []
    const collected = (async () => {
      for await (const event of watch) {
        if (event.kind === 'announced') {
          namespaces.push(event.namespace.join('/'))
        }
      }
    })()
    await new Promise((resolve) => setTimeout(resolve, waitMs))
    await watch.close()
    await collected
    return namespaces
  } finally {
    session.close()
  }
}

/// Starts a LivePlayer on a replay namespace and then reads its events on the same session,
/// sharing one BroadcastCatalog between them.
export async function readEventsWithPlayer(
  relay: string,
  namespace: string[],
  participant: string
): Promise<unknown[]> {
  const session = await MoqSession.connect(relay)
  const catalog = new BroadcastCatalog(session, namespace)
  const container = document.createElement('div')
  document.body.append(container)
  const player = new LivePlayer({ container })
  try {
    await player.start(session, namespace, catalog)
    return await readRecordedEvents(catalog, participant)
  } finally {
    await player.dispose()
    await catalog.close()
    session.close()
    container.remove()
  }
}

export type GroupReplay = {
  range: PlaybackGroupState['range']
  /// The earliest start of the players' ranges.
  mediaStartMicros: number
  events: RecordedEvent[]
  positionMicros: number | undefined
  /// `shownEvents` at the position, as `participant: text`.
  shown: string[]
}

/// Replays `sources` in one PlaybackGroup: a LivePlayer for each source with media, and the recorded events of
/// every source added to the group. Once every player has its range, seeks to the earliest event.
export async function replayInGroup(
  relay: string,
  sources: { namespace: string[]; participant: string; media: boolean }[]
): Promise<GroupReplay> {
  const session = await MoqSession.connect(relay)
  const group = new PlaybackGroup()
  group.pause()
  const catalogs: BroadcastCatalog[] = []
  const players: LivePlayer[] = []
  const containers: HTMLElement[] = []
  const events: RecordedEvent[] = []
  try {
    for (const { namespace, participant, media } of sources) {
      const catalog = new BroadcastCatalog(session, namespace)
      catalogs.push(catalog)
      if (media) {
        const container = document.createElement('div')
        document.body.append(container)
        containers.push(container)
        const player = new LivePlayer({ container })
        players.push(player)
        group.add(player)
        await player.start(session, namespace, catalog)
      }
      const read = await readRecordedEvents(catalog, participant)
      group.addEvents(read)
      events.push(...read)
    }
    const deadline = Date.now() + 20_000
    while (!players.every((player) => player.state.seek.seekable)) {
      if (Date.now() > deadline) {
        throw new Error('a player has no range')
      }
      await new Promise((resolve) => setTimeout(resolve, 100))
    }
    group.seek(Math.min(...events.map(({ atMicros }) => atMicros)))
    return {
      range: group.state.range,
      mediaStartMicros: Math.min(...players.map((player) => player.state.seek.replayableStartSeconds * 1_000_000)),
      events,
      positionMicros: group.state.positionMicros,
      shown: group.shownEvents(events).events.map(({ participant, text }) => `${participant}: ${text}`)
    }
  } finally {
    await Promise.allSettled(players.map((player) => player.dispose()))
    await Promise.allSettled(catalogs.map((catalog) => catalog.close()))
    session.close()
    for (const container of containers) {
      container.remove()
    }
  }
}
