import {
  type Announcement,
  MoqSession,
  type MoqNamespaceWatch,
  type MoqSubscription,
  type ReceivedObject,
  SessionClosedError,
  type TrackWriter
} from 'moq-wasm'
import { connectOptions } from '../../utils/access'
import { setUpRelayUrlControls } from '../../utils/relayPicker'
import { element, getErrorMessage, parseTrackNamespace, buildDefaultTrackNamespace } from '../../utils/page'
import { startPageTelemetry } from '../../utils/pageTelemetry'
import { t } from '../../utils/i18n'

let session: MoqSession | undefined
let announcement: Announcement | undefined
let watch: MoqNamespaceWatch | undefined
let writer: TrackWriter | undefined
let subscription: MoqSubscription | undefined
startPageTelemetry('message', () => value('url'))

function value(id: string): string {
  return element<HTMLInputElement>(id).value.trim()
}

function checked(id: string): boolean {
  return element<HTMLInputElement>(id).checked
}

function namespace(id: string): string[] {
  return parseTrackNamespace(value(id))
}

function setSendStatus(message: string): void {
  element('send-status').textContent = message
}

function showReceived(text: string): void {
  const line = document.createElement('p')
  line.textContent = text
  element('received-text').prepend(line)
}

function describeObject({ groupId, objectId, objectPayload }: ReceivedObject): string {
  return `${groupId}/${objectId}: ${new TextDecoder().decode(objectPayload.subarray(0, 80))}`
}

function connected(): MoqSession {
  if (!session) {
    throw new Error('not connected')
  }
  return session
}

function published(): TrackWriter {
  if (!writer) {
    throw new Error('publish a track first')
  }
  return writer
}

async function send(label: string, request: () => Promise<unknown>): Promise<void> {
  try {
    await request()
    setSendStatus(t(`${label} を送信しました`, `Sent ${label}`))
  } catch (error) {
    setSendStatus(t(`${label} に失敗しました: ${getErrorMessage(error)}`, `Failed ${label}: ${getErrorMessage(error)}`))
  }
}

function onClick(id: string, handler: () => unknown): void {
  element(id).addEventListener('click', handler)
}

function readSubscription(received: MoqSubscription): void {
  void received.done.then((done) => done && showReceived(`[subscribe] PUBLISH_DONE ${done.code}: ${done.reason}`))
  void (async () => {
    for await (const object of received) {
      showReceived(`[subscribe] ${describeObject(object)}`)
    }
  })().catch((error: unknown) => {
    if (error instanceof SessionClosedError) {
      setSendStatus(getErrorMessage(error))
    } else {
      console.warn('[message] subscription read ended', error)
    }
  })
}

function showWritten(groupId: bigint | undefined): void {
  if (groupId === undefined) {
    showReceived('[write] cached; no subscriber took it')
    return
  }
  showReceived(`[write] group ${groupId}`)
  // FETCH the whole group just written.
  for (const id of ['fetch-start-group', 'fetch-end-group']) {
    element<HTMLInputElement>(id).value = groupId.toString()
  }
  for (const id of ['fetch-start-object', 'fetch-end-object']) {
    element<HTMLInputElement>(id).value = '0'
  }
}

function reset(): void {
  session = undefined
  announcement = undefined
  watch = undefined
  writer = undefined
  subscription = undefined
}

onClick('connectBtn', async () => {
  try {
    const opened = await MoqSession.connect(value('url'), connectOptions())
    session = opened
    void opened.closed.then(({ code, reason }) => {
      console.info('connection closed', { code, reason })
      if (session === opened) {
        reset()
      }
    })
    setSendStatus(t('接続しました', 'Connected'))
  } catch (error) {
    setSendStatus(t(`接続に失敗しました: ${getErrorMessage(error)}`, `Failed to connect: ${getErrorMessage(error)}`))
  }
})

onClick('closeBtn', () => {
  session?.close()
  reset()
  setSendStatus(t('切断しました', 'Closed'))
})

onClick('announceBtn', () =>
  send('PUBLISH_NAMESPACE', async () => {
    announcement = await connected().announce(namespace('announce-namespace'))
  })
)

onClick('withdrawBtn', () =>
  send('PUBLISH_NAMESPACE_DONE', async () => {
    await announcement?.close()
    announcement = undefined
  })
)

onClick('watchBtn', () =>
  send('SUBSCRIBE_NAMESPACE', async () => {
    const opened = await connected().watchNamespaces(namespace('watch-prefix'))
    watch = opened
    void (async () => {
      for await (const { kind, namespace } of opened) {
        showReceived(`[namespace] ${kind} ${namespace.join('/')}`)
      }
    })().catch((error: unknown) => {
      if (error instanceof SessionClosedError) {
        setSendStatus(getErrorMessage(error))
      } else {
        console.warn('[message] namespace watch ended', error)
      }
    })
  })
)

onClick('unwatchBtn', () =>
  send('UNSUBSCRIBE_NAMESPACE', async () => {
    await watch?.close()
    watch = undefined
  })
)

onClick('publishTrackBtn', async () => {
  try {
    const trackNamespace = namespace('publish-namespace')
    const track = value('publish-track')
    writer = await connected().publishTrack(trackNamespace, track, {
      retentionMs: Number(value('publish-retention')),
      publish: checked('publish-publish')
    })
    setSendStatus(
      t(`publishTrack しました: ${trackNamespace.join('/')}/${track}`, `Published ${trackNamespace.join('/')}/${track}`)
    )
  } catch (error) {
    setSendStatus(
      t(`publishTrack に失敗しました: ${getErrorMessage(error)}`, `Failed publishTrack: ${getErrorMessage(error)}`)
    )
  }
})

onClick('writeBtn', () =>
  send('OBJECT', async () => {
    showWritten(
      await published().write(new TextEncoder().encode(value('write-payload')), checked('write-new-group'), undefined)
    )
  })
)

onClick('writeGroupBtn', () =>
  send('OBJECT', async () => {
    showWritten(await published().writeGroup(new TextEncoder().encode(value('write-payload'))))
  })
)

onClick('subscribeBtn', () =>
  send('SUBSCRIBE', async () => {
    const received = await connected().subscribe(namespace('subscribe-namespace'), value('subscribe-track'), {
      filter: value('subscribe-filter') as 'largestObject' | 'nextGroupStart',
      forward: checked('subscribe-forward'),
      priority: Number(value('subscribe-priority'))
    })
    subscription = received
    readSubscription(received)
  })
)

onClick('setForwardBtn', () =>
  send('SUBSCRIBE_UPDATE', async () => {
    if (!subscription) {
      throw new Error('subscribe first')
    }
    await subscription.setForward(checked('subscribe-forward'))
  })
)

onClick('unsubscribeBtn', () =>
  send('UNSUBSCRIBE', async () => {
    await subscription?.close()
    subscription = undefined
  })
)

onClick('fetchBtn', () =>
  send('FETCH', async () => {
    const fetched = await connected().fetch(
      namespace('fetch-namespace'),
      value('fetch-track'),
      { groupId: BigInt(value('fetch-start-group')), objectId: BigInt(value('fetch-start-object')) },
      { groupId: BigInt(value('fetch-end-group')), objectId: BigInt(value('fetch-end-object')) }
    )
    let count = 0
    for await (const object of fetched) {
      count += 1
      showReceived(`[fetch] ${describeObject(object)}`)
    }
    console.info(`FETCH stream finished after ${count} objects`)
  })
)

onClick('trackStatusBtn', () =>
  send('TRACK_STATUS', async () => {
    const largest = await connected().trackStatus(namespace('track-status-namespace'), value('track-status-track'))
    showReceived(`[track status] largest ${largest ? `${largest.groupId}/${largest.objectId}` : 'none'}`)
  })
)

setUpRelayUrlControls(element('url'), element('urlPresets'))
const defaultNamespace = buildDefaultTrackNamespace()
for (const id of [
  'announce-namespace',
  'watch-prefix',
  'publish-namespace',
  'subscribe-namespace',
  'fetch-namespace',
  'track-status-namespace'
]) {
  element<HTMLInputElement>(id).value = defaultNamespace
}
