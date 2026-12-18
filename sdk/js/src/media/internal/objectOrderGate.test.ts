import { expect, test } from '@playwright/test'
import { FakeMediaEnvironment } from '../player/testing/fakeMediaEnvironment'
import { ObjectOrderGate, REORDER_HOLD_MS } from './objectOrderGate'
import type { SubgroupObjectWithLoc } from './jitterBufferTypes'

let environment: FakeMediaEnvironment

test.beforeEach(() => {
  environment = FakeMediaEnvironment.install({ outputLatencySeconds: 0 })
})

test.afterEach(() => {
  environment.uninstall()
})

function datagram(objectId: number): SubgroupObjectWithLoc {
  return {
    subgroupId: 0n,
    objectId: BigInt(objectId),
    objectPayloadLength: 1,
    objectPayload: Uint8Array.of(0),
    objectStatus: undefined
  }
}

function recordingGate(): { gate: ObjectOrderGate; released: string[] } {
  const released: string[] = []
  const gate = new ObjectOrderGate((groupId, object) => released.push(`${groupId}/${object.objectId}`))
  return { gate, released }
}

test('the first object of a later group is released at once, without an End of Group', () => {
  // Arrange
  const { gate, released } = recordingGate()
  gate.push(1n, datagram(0))
  gate.push(1n, datagram(1))

  // Act
  gate.push(2n, datagram(0))

  // Assert
  expect(released).toEqual(['1/0', '1/1', '2/0'])
})

test('an object the network reordered is released before the object that overtook it', () => {
  // Arrange
  const { gate, released } = recordingGate()
  gate.push(1n, datagram(0))
  gate.push(1n, datagram(2))

  // Act
  environment.advanceTo(environment.nowMs + REORDER_HOLD_MS - 1)
  gate.push(1n, datagram(1))

  // Assert
  expect(released).toEqual(['1/0', '1/1', '1/2'])
})

test('the object after a lost one is released once it has waited the reorder hold', () => {
  // Arrange
  const { gate, released } = recordingGate()
  gate.push(1n, datagram(0))
  gate.push(1n, datagram(2))
  gate.push(1n, datagram(3))

  // Act
  environment.advanceTo(environment.nowMs + REORDER_HOLD_MS - 1)
  const releasedBeforeHold = [...released]
  environment.advanceTo(environment.nowMs + 1)

  // Assert
  expect(releasedBeforeHold).toEqual(['1/0'])
  expect(released).toEqual(['1/0', '1/2', '1/3'])
})

test('a later object keeps its own hold when an earlier gap fills', () => {
  // Arrange: object 2 waits for 1, then object 4 waits for 3
  const { gate, released } = recordingGate()
  gate.push(1n, datagram(0))
  gate.push(1n, datagram(2))
  environment.advanceTo(environment.nowMs + REORDER_HOLD_MS - 5)
  gate.push(1n, datagram(4))

  // Act
  gate.push(1n, datagram(1))
  environment.advanceTo(environment.nowMs + 5)
  const releasedWhenTheFirstHoldEnds = [...released]
  environment.advanceTo(environment.nowMs + REORDER_HOLD_MS)

  // Assert
  expect(releasedWhenTheFirstHoldEnds).toEqual(['1/0', '1/1', '1/2'])
  expect(released).toEqual(['1/0', '1/1', '1/2', '1/4'])
})

test('an object arriving after a later one was released is dropped, as is a duplicate', () => {
  // Arrange
  const { gate, released } = recordingGate()
  gate.push(1n, datagram(0))
  gate.push(1n, datagram(2))
  environment.advanceTo(environment.nowMs + REORDER_HOLD_MS)

  // Act
  gate.push(1n, datagram(1))
  gate.push(1n, datagram(2))

  // Assert
  expect(released).toEqual(['1/0', '1/2'])
})

test('a reset releases the held objects in order and takes an earlier group of another track', () => {
  // Arrange
  const { gate, released } = recordingGate()
  gate.push(5n, datagram(0))
  gate.push(5n, datagram(3))
  gate.push(5n, datagram(2))

  // Act
  gate.reset()
  gate.push(1n, datagram(7))

  // Assert
  expect(released).toEqual(['5/0', '5/2', '5/3', '1/7'])
})

test('objects of one group arriving in any order within the hold are released in order', () => {
  for (const order of permutations([0, 1, 2, 3, 4])) {
    // Arrange
    const { gate, released } = recordingGate()

    // Act
    for (const objectId of order) {
      gate.push(1n, datagram(objectId))
      environment.advanceTo(environment.nowMs + 1)
    }
    environment.advanceTo(environment.nowMs + REORDER_HOLD_MS)

    // Assert: the object that arrived first opens the track
    const expected = order.filter((objectId) => objectId >= order[0]).sort((left, right) => left - right)
    expect(released, `arrival order ${order}`).toEqual(expected.map((objectId) => `1/${objectId}`))
  }
})

function permutations(values: number[]): number[][] {
  if (values.length <= 1) {
    return [values]
  }
  return values.flatMap((value, index) =>
    permutations([...values.slice(0, index), ...values.slice(index + 1)]).map((rest) => [value, ...rest])
  )
}
