import { expect, test } from '@playwright/test'
import { type DeliveryRow, StreamMonitor, playheadReceivedAt, renderDeliveryGrid } from './streamMonitor'

type DeliveryGrid = { row: string; cells: string[] }

function deliveryGrid(monitor: StreamMonitor, row: DeliveryRow): DeliveryGrid {
  const svg = { innerHTML: '', getBoundingClientRect: () => ({ width: 800 }), setAttribute: () => {} }
  renderDeliveryGrid(svg as unknown as SVGSVGElement, monitor.snapshot(), [row], 3)
  const [title, ...cells] = [...svg.innerHTML.matchAll(/<title>([^<]*)<\/title>/g)].map(([, text]) => text)
  return { row: title, cells }
}

test('subscribe streams are one group each, also before their first object', () => {
  // Arrange
  const monitor = new StreamMonitor()
  monitor.object(1n, 10n, 0n, 100, false, 1_000, 0)
  monitor.object(1n, 10n, 1n, 100, false, 1_050, 40_000)
  monitor.object(1n, 10n, 2n, 0, true, 1_060)
  monitor.opened(1n, 11n, 1_100)
  const playhead = { kind: 'subscribe' as const, deliveryId: 1n, groupId: 10n, objectId: 1n, captureMicros: 40_000 }

  // Act
  const grid = deliveryGrid(monitor, { label: 'video', kind: 'subscribe', deliveryId: 1n })
  const receivedAt = playheadReceivedAt(monitor.snapshot(), playhead)

  // Assert
  expect(receivedAt).toBe(1_050)
  expect(grid.row).toContain('2 groups, 2 objects per group, 40.0 ms per object')
  expect(grid.cells.slice(0, 4)).toEqual([
    'video group 10 object 0: received',
    'video group 10 object 1: received',
    'video group 11 object 0: missing',
    'video group 11 object 1: missing'
  ])
})

test('a FETCH stream keeps the objects of each of its groups apart', () => {
  // Arrange
  const monitor = new StreamMonitor()
  monitor.fetchObject(7n, 'video', 10n, 0n, 100, 0, 1_000)
  monitor.fetchObject(7n, 'video', 10n, 1n, 100, 40_000, 1_010)
  monitor.fetchObject(7n, 'video', 11n, 0n, 100, 80_000, 1_020)
  const playhead = { kind: 'fetch' as const, deliveryId: 7n, groupId: 11n, objectId: 0n, captureMicros: 80_000 }

  // Act
  const grid = deliveryGrid(monitor, { label: 'review', kind: 'fetch', deliveryId: 7n })
  const receivedAt = playheadReceivedAt(monitor.snapshot(), playhead)

  // Assert
  expect(receivedAt).toBe(1_020)
  expect(grid.row).toContain('2 groups, 2 objects per group, 40.0 ms per object')
  expect(grid.cells.slice(0, 4)).toEqual([
    'review group 10 object 0: received',
    'review group 10 object 1: received',
    'review group 11 object 0: received',
    'review group 11 object 1: missing'
  ])
})
