import type { Id, SeriesTarget } from './api'
import type { Selection, Visibility } from './selection'
import { type RelayedVia, type Route, type Topology, relativeNamespace, trackKeyOf } from './topology'
import { t } from '../../../utils/i18n'

export interface LineRef {
  label: string
  relayId: string
  target: SeriesTarget
  metric: string
}

export interface ChartSpec {
  title: string
  unit: string
  lines: LineRef[]
  totalLabel?: string
}

export interface ChartGroup {
  name: string
  charts: ChartSpec[]
}

const UP = '↑'
const DOWN = '↓'

const groups = (entries: [string, (ChartSpec | null)[]][]): ChartGroup[] =>
  entries
    .map(([name, specs]) => ({ name, charts: specs.filter((spec): spec is ChartSpec => spec !== null) }))
    .filter((group) => group.charts.length > 0)

function chart(title: string, unit: string, lines: (LineRef | null | false)[]): ChartSpec | null {
  const present = lines.filter((line): line is LineRef => Boolean(line))
  return present.length ? { title, unit, lines: present } : null
}

const trackLabel = (namespace: string, name: string) => `${relativeNamespace(namespace)} / ${name}`

function subscriptionLines(routes: Route[], metric: string): LineRef[] {
  return routes.map((route) => ({
    label: trackLabel(route.namespace, route.name),
    relayId: route.subscriberRelayId,
    target: {
      target: 'subscription',
      subscriber_session_id: route.subscription.subscriber_session_id,
      request_id: route.subscription.request_id
    },
    metric
  }))
}

function trackLines(topology: Topology, relayId: string, publisherSessionId: Id, visible: Visibility, metric: string) {
  const snapshot = topology.relays.find((relay) => relay.id === relayId)?.snapshot
  return (snapshot?.tracks ?? [])
    .filter(
      (track) =>
        track.publisher_session_id === publisherSessionId &&
        (!visible.trackKeys || visible.trackKeys.has(trackKeyOf(track.namespace, track.name)))
    )
    .map((track): LineRef => ({
      label: trackLabel(track.namespace, track.name),
      relayId,
      target: {
        target: 'track',
        publisher_session_id: publisherSessionId,
        namespace: track.namespace,
        name: track.name
      },
      metric
    }))
}

/** The app's client sessions on the relay. The relay's own figures are in HyperDX, for operators only. */
function relayCharts(relayId: string): ChartGroup[] {
  const relay: SeriesTarget = { target: 'relay' }
  const line = (label: string, target: SeriesTarget, metric: string): LineRef => ({ label, relayId, target, metric })
  return groups([
    [
      t('ネットワーク', 'Network'),
      [
        chart(t('スループット', 'Throughput'), 'Mbps', [
          line(t('受信', 'Ingress'), relay, 'ingress_mbps'),
          line(t('送信', 'Egress'), relay, 'egress_mbps')
        ]),
        chart(t('送信損失（ビットレート加重）', 'Egress loss (bitrate-weighted)'), '%', [
          line(t('損失', 'Loss'), relay, 'egress_loss_percent')
        ]),
        chart(t('輻輳イベント', 'Congestion events'), '/s', [line(t('イベント', 'Events'), relay, 'congestion_per_s')]),
        chart(t('フロー制御による停止', 'Flow-control blocked'), '/s', [
          line(t('Relay のウィンドウで停止したクライアント', 'Clients by relay window'), relay, 'peers_blocked_per_s'),
          line(t('クライアントのウィンドウで停止した Relay', 'Relay by client windows'), relay, 'relay_blocked_per_s')
        ]),
        chart(t('クライアントによるストリームのリセット', 'Streams reset by clients'), '/s', [
          line(t('リセット', 'Resets'), relay, 'peer_resets_per_s')
        ])
      ]
    ],
    [
      t('セッション', 'Sessions'),
      [
        chart(t('クライアントセッション', 'Client sessions'), '', [
          line(t('クライアント', 'Clients'), relay, 'sessions')
        ])
      ]
    ]
  ])
}

interface Direction {
  uplink: boolean
  downlink: boolean
  /** 'session' charts the whole session's bitrate. */
  bitrate: 'session' | ChartSpec | null
}

function sessionCharts(
  topology: Topology,
  relayId: string,
  sessionId: Id,
  visible: Visibility,
  received: Route[],
  direction: Direction
): ChartGroup[] {
  const session: SeriesTarget = { target: 'session', session_id: sessionId }
  const line = (label: string, metric: string): LineRef => ({ label, relayId, target: session, metric })
  const { uplink, downlink, bitrate } = direction
  return groups([
    [
      t('メディア', 'Media'),
      [
        bitrate === 'session'
          ? chart(t('ビットレート', 'Bitrate'), 'Mbps', [
              uplink && line(t(`${UP} Relay が受信`, `${UP} received by relay`), 'received_mbps'),
              downlink && line(t(`${DOWN} Relay が送信`, `${DOWN} sent by relay`), 'sent_mbps')
            ])
          : bitrate,
        uplink
          ? chart(
              t('Object 到着間隔の最大値', 'Max object arrival gap'),
              'ms',
              trackLines(topology, relayId, sessionId, visible, 'max_arrival_gap_ms')
            )
          : null,
        downlink ? chart(t('配信遅延', 'Delivery lag'), 'ms', subscriptionLines(received, 'lag_ms')) : null
      ]
    ],
    [
      t('トランスポート', 'Transport'),
      [
        chart('RTT', 'ms', [line('RTT', 'rtt_ms')]),
        downlink ? chart(t('下り損失', 'Downlink loss'), '%', [line(t('損失', 'Loss'), 'loss_percent')]) : null,
        downlink ? chart('cwnd', 'KB', [line('cwnd', 'cwnd_kb')]) : null,
        downlink
          ? chart(t('輻輳イベント', 'Congestion events'), '/s', [line(t('イベント', 'Events'), 'congestion_per_s')])
          : null
      ]
    ],
    [
      t('ストリーム', 'Streams'),
      [
        chart(t('フロー制御による停止', 'Flow-control blocked'), '/s', [
          uplink &&
            line(
              t(`${UP} Relay のウィンドウで停止したクライアント`, `${UP} client by relay window`),
              'peer_blocked_per_s'
            ),
          downlink &&
            line(
              t(`${DOWN} クライアントのウィンドウで停止した Relay`, `${DOWN} relay by client window`),
              'relay_blocked_per_s'
            )
        ]),
        chart(t('クライアントからのストリーム信号', 'Stream signals from client'), '/s', [
          uplink && line(`${UP} RESET_STREAM`, 'peer_resets_per_s'),
          downlink && line(`${DOWN} STOP_SENDING`, 'stop_sending_per_s')
        ]),
        downlink
          ? chart(
              t('Relay によるストリームのリセット', 'Streams reset by relay'),
              '/s',
              subscriptionLines(received, 'resets_per_s')
            )
          : null
      ]
    ]
  ])
}

function meshCharts(topology: Topology): ChartGroup[] {
  const relayIds = topology.relays.map((relay) => relay.id).sort()
  const perRelay = (target: SeriesTarget, metric: string): LineRef[] =>
    relayIds.map((relayId) => ({ label: relayId, relayId, target, metric }))
  const relay: SeriesTarget = { target: 'relay' }
  const total = t('すべての Relay', 'All relays')
  return groups([
    [
      t('ネットワーク', 'Network'),
      [
        { title: t('送信', 'Egress'), unit: 'Mbps', lines: perRelay(relay, 'egress_mbps'), totalLabel: total },
        { title: t('受信', 'Ingress'), unit: 'Mbps', lines: perRelay(relay, 'ingress_mbps'), totalLabel: total },
        {
          title: t('送信損失（ビットレート加重）', 'Egress loss (bitrate-weighted)'),
          unit: '%',
          lines: perRelay(relay, 'egress_loss_percent')
        },
        {
          title: t('輻輳イベント', 'Congestion events'),
          unit: '/s',
          lines: perRelay(relay, 'congestion_per_s'),
          totalLabel: total
        }
      ]
    ],
    [
      t('セッション', 'Sessions'),
      [
        {
          title: t('クライアントセッション', 'Client sessions'),
          unit: '',
          lines: perRelay(relay, 'sessions'),
          totalLabel: total
        }
      ]
    ]
  ])
}

export function chartGroups(topology: Topology, selection: Selection, visible: Visibility): ChartGroup[] {
  if (!selection) return []
  if (selection.kind === 'mesh') return meshCharts(topology)
  if (selection.kind === 'relay') return relayCharts(selection.id)
  if (selection.kind === 'client') {
    const client = topology.clients.get(selection.id)
    if (!client) return []
    const received = visible.routes.filter((route) => route.subscriber === client.key)
    return sessionCharts(topology, client.relayId, client.session.session_id, visible, received, {
      uplink: client.trackCount > 0,
      downlink: received.length > 0,
      bitrate: 'session'
    })
  }
  const link = topology.links.get(selection.id)
  if (!link) return []
  const carried = visible.routes.filter((route) => link.routes.includes(route.key))
  if (link.relayedVia) return interRelayCharts(topology, link.relayedVia, carried, visible)
  if (!link.measured) return []
  const { relayId, session } = link.measured
  if (link.kind === 'uplink') {
    return sessionCharts(topology, relayId, session.session_id, visible, [], {
      uplink: true,
      downlink: false,
      bitrate: chart(
        t('ビットレート', 'Bitrate'),
        'Mbps',
        trackLines(topology, relayId, session.session_id, visible, 'received_mbps')
      )
    })
  }
  return sessionCharts(topology, relayId, session.session_id, visible, carried, {
    uplink: false,
    downlink: true,
    bitrate: chart(t('ビットレート', 'Bitrate'), 'Mbps', subscriptionLines(carried, 'sent_mbps'))
  })
}

/**
 * The app's tracks on a link between relays. The relay session they cross carries every app's
 * traffic, so its transport figures are not the app's to see; only the tracks' own counters are.
 */
function interRelayCharts(topology: Topology, via: RelayedVia, carried: Route[], visible: Visibility): ChartGroup[] {
  const { relayId, sessionId, bySender } = via
  if (!bySender) {
    return groups([
      [
        t('メディア', 'Media'),
        [
          chart(
            t('ビットレート', 'Bitrate'),
            'Mbps',
            trackLines(topology, relayId, sessionId, visible, 'received_mbps')
          )
        ]
      ]
    ])
  }
  const sender = topology.relays.find((relay) => relay.id === relayId)?.snapshot
  const carriedTracks = new Set(carried.map((route) => route.trackKey))
  const relayed = (sender?.subscriptions ?? []).filter(
    (subscription) =>
      subscription.subscriber_session_id === sessionId &&
      carriedTracks.has(trackKeyOf(subscription.namespace, subscription.name))
  )
  const lines = (metric: string) =>
    relayed.map((subscription): LineRef => ({
      label: trackLabel(subscription.namespace, subscription.name),
      relayId,
      target: {
        target: 'subscription',
        subscriber_session_id: subscription.subscriber_session_id,
        request_id: subscription.request_id
      },
      metric
    }))
  return groups([
    [
      t('メディア', 'Media'),
      [
        chart(t('ビットレート', 'Bitrate'), 'Mbps', lines('sent_mbps')),
        chart(t('配信遅延', 'Delivery lag'), 'ms', lines('lag_ms'))
      ]
    ],
    [
      t('ストリーム', 'Streams'),
      [chart(t('Relay によるストリームのリセット', 'Streams reset by relay'), '/s', lines('resets_per_s'))]
    ]
  ])
}
