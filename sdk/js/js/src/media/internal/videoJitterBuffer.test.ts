import { expect, test } from '@playwright/test'
import { VideoJitterBuffer, type VideoJitterBufferEntry } from './videoJitterBuffer'

/// The buffer's `MAX_ENTRIES`.
const CAPACITY = 9_000

type Id = [groupId: number, objectId: number]

/// `receivedAtMs` numbers the entries in the order they are pushed.
function entry([groupId, objectId]: Id, receivedAtMs: number): VideoJitterBufferEntry {
  return {
    groupId: BigInt(groupId),
    objectId: BigInt(objectId),
    receivedAtMs,
    chunk: {} as EncodedVideoChunk
  }
}

function drain(buffer: VideoJitterBuffer): [number, number, number][] {
  const left: [number, number, number][] = []
  for (let next = buffer.pop(); next; next = buffer.pop()) {
    left.push([Number(next.groupId), Number(next.objectId), next.receivedAtMs])
  }
  return left
}

function permutations<T>(items: T[]): T[][] {
  if (items.length <= 1) {
    return [items]
  }
  return items.flatMap((item, index) =>
    permutations([...items.slice(0, index), ...items.slice(index + 1)]).map((rest) => [item, ...rest])
  )
}

test('video objects leave the jitter buffer in group then object order, whatever order they arrive in', () => {
  // Arrange
  const ids: Id[] = [
    [9, 4],
    [9, 5],
    [10, 0],
    [10, 1],
    [11, 0]
  ]
  const expected = ids.map(([groupId, objectId]) => [groupId, objectId])

  // Act
  const orders = permutations(ids).map((arrival) => {
    const buffer = new VideoJitterBuffer()
    arrival.forEach((id, index) => buffer.push(entry(id, index)))
    return drain(buffer).map(([groupId, objectId]) => [groupId, objectId])
  })

  // Assert
  expect(orders).toEqual(orders.map(() => expected))
})

test('a video object with the ID of a buffered one leaves after it', () => {
  // Arrange
  const buffer = new VideoJitterBuffer()
  buffer.push(entry([3, 1], 0))
  buffer.push(entry([3, 2], 1))
  buffer.push(entry([3, 0], 2))

  // Act
  buffer.push(entry([3, 1], 3))

  // Assert
  expect(drain(buffer)).toEqual([
    [3, 0, 2],
    [3, 1, 0],
    [3, 1, 3],
    [3, 2, 1]
  ])
})

test('peeking at the jitter buffer shows the next video object without taking it', () => {
  // Arrange
  const buffer = new VideoJitterBuffer()
  buffer.push(entry([5, 1], 0))
  buffer.push(entry([5, 0], 1))

  // Act
  const peeked = [buffer.peek(), buffer.peek()]
  const popped = buffer.pop()
  const next = buffer.peek()

  // Assert
  expect(peeked.map((head) => head?.receivedAtMs)).toEqual([1, 1])
  expect(popped?.receivedAtMs).toBe(1)
  expect(next?.receivedAtMs).toBe(0)
})

test('an empty jitter buffer has no video object to pop or peek at', () => {
  // Arrange
  const fresh = new VideoJitterBuffer()
  const drained = new VideoJitterBuffer()
  drained.push(entry([1, 0], 0))
  drained.pop()

  // Act / Assert
  expect([fresh.pop(), fresh.peek(), drained.pop(), drained.peek()]).toEqual([null, null, null, null])
})

test('a full jitter buffer drops its next video object to take one more', () => {
  // Arrange
  const buffer = new VideoJitterBuffer()
  for (let objectId = 0; objectId < CAPACITY; objectId += 1) {
    buffer.push(entry([1, objectId], objectId))
  }

  // Act
  buffer.push(entry([1, CAPACITY], CAPACITY))

  // Assert
  const left = drain(buffer)
  expect(left).toHaveLength(CAPACITY)
  expect(left[0]).toEqual([1, 1, 1])
  expect(left.at(-1)).toEqual([1, CAPACITY, CAPACITY])
})
