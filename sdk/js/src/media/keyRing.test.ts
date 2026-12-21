import { expect, test } from '@playwright/test'
import { KeyRing, type KeyRotationNeeded } from './keyRing'
import { collectReportedErrors } from './internal/testing/reportedErrors'
import { settle } from '../testing/settle'

const reported = collectReportedErrors()

type FakeEvent = {
  keyId: bigint
  namespace: string[]
  trackName: string
  freed: boolean
  free(): void
}

class FakeWatch {
  closed = 0
  freed = 0
  private queue: FakeEvent[] = []
  private pending: ((event: FakeEvent | undefined) => void) | undefined

  async next(): Promise<FakeEvent | undefined> {
    if (this.queue.length > 0) {
      return this.queue.shift()
    }
    if (this.closed > 0) {
      return undefined
    }
    return new Promise((resolve) => {
      this.pending = resolve
    })
  }

  push(event: Omit<FakeEvent, 'freed' | 'free'>): FakeEvent {
    const pushed: FakeEvent = {
      ...event,
      freed: false,
      free: () => {
        pushed.freed = true
      }
    }
    const resolve = this.pending
    this.pending = undefined
    if (resolve) {
      resolve(pushed)
    } else {
      this.queue.push(pushed)
    }
    return pushed
  }

  close(): void {
    this.closed += 1
    const resolve = this.pending
    this.pending = undefined
    resolve?.(undefined)
  }

  free(): void {
    this.freed += 1
  }
}

type NativeKeyRing = {
  addKey(keyId: bigint, key: Uint8Array): void
  setSendKey(keyId: bigint): void
  removeKey(keyId: bigint): void
  rotationWatch(): FakeWatch
}

function keyRingFrom(native: NativeKeyRing): KeyRing {
  return new (KeyRing as unknown as new (inner: NativeKeyRing) => KeyRing)(native)
}

test('KeyRing validates keys and key ids, and surfaces native key errors', () => {
  // Arrange
  const key = new Uint8Array(16)

  // Act / Assert: constructors and addKey validate key length and type
  expect(() => KeyRing.withSendKey(1n, new Uint8Array(15))).toThrow(RangeError)
  expect(() => KeyRing.withSendKey(1n, new Uint8Array(15))).toThrow(/16 bytes/)
  expect(() => KeyRing.withSendKey(-1n, key)).toThrow(RangeError)
  expect(() => KeyRing.withSendKey(1n, 'key' as unknown as Uint8Array)).toThrow(TypeError)
  const ring = KeyRing.withSendKey(1n, key)
  expect(ring).toBeInstanceOf(KeyRing)
  expect(KeyRing.receiveOnly()).toBeInstanceOf(KeyRing)
  expect(() => ring.addKey(2n, new Uint8Array(15))).toThrow(RangeError)

  // Arrange: a native handle whose key-set operations reject invalid operations
  const calls: string[] = []
  const native: NativeKeyRing = {
    addKey: (keyId) => calls.push(`add ${keyId}`),
    setSendKey: (keyId) => {
      calls.push(`set ${keyId}`)
      if (keyId === 2n) {
        throw new Error('key id 2 is not in the key set')
      }
    },
    removeKey: (keyId) => {
      calls.push(`remove ${keyId}`)
      if (keyId === 1n) {
        throw new Error('cannot remove active send key id 1; rotate first')
      }
    },
    rotationWatch: () => new FakeWatch()
  }
  const keyed = keyRingFrom(native)

  // Act / Assert: valid operations reach native; native errors surface
  keyed.addKey(2n, key)
  expect(() => keyed.setSendKey(2n)).toThrow('key id 2 is not in the key set')
  expect(() => keyed.removeKey(1n)).toThrow('active send key')
  expect(calls).toEqual(['add 2', 'set 2', 'remove 1'])
})

test('onKeyRotationNeeded delivers events until unsubscribed and reports throwing callbacks', async () => {
  // Arrange
  const throwingWatch = new FakeWatch()
  const receivingWatch = new FakeWatch()
  const watches = [throwingWatch, receivingWatch]
  const ring = keyRingFrom({
    addKey: () => {},
    setSendKey: () => {},
    removeKey: () => {},
    rotationWatch: () => watches.shift()!
  })
  const received: KeyRotationNeeded[] = []
  expect(() => ring.onKeyRotationNeeded(undefined as unknown as (event: KeyRotationNeeded) => void)).toThrow(TypeError)

  // Act: a throwing callback and a recording one receive an event
  const unsubscribeThrowing = ring.onKeyRotationNeeded(() => {
    throw new Error('callback bug')
  })
  const unsubscribe = ring.onKeyRotationNeeded((event) => received.push(event))
  const first = throwingWatch.push({ keyId: 7n, namespace: ['anon', 'room'], trackName: 'video' })
  receivingWatch.push({ keyId: 7n, namespace: ['anon', 'room'], trackName: 'video' })
  await settle()

  // Assert: the event was delivered, freed, and the throwing callback reported
  expect(received).toEqual([{ keyId: 7n, namespace: ['anon', 'room'], trackName: 'video' }])
  expect(first.freed).toBe(true)
  expect(reported.map(String)).toEqual(['Error: callback bug'])

  // Act: unsubscribe stops both watches and frees them
  unsubscribeThrowing()
  unsubscribe()
  unsubscribe()
  await settle()

  // Assert: no further callbacks and each watch closed and freed once
  expect(throwingWatch.closed).toBe(1)
  expect(receivingWatch.closed).toBe(1)
  expect(throwingWatch.freed).toBe(1)
  expect(receivingWatch.freed).toBe(1)
  receivingWatch.push({ keyId: 8n, namespace: ['anon', 'room'], trackName: 'audio' })
  await settle()
  expect(received).toHaveLength(1)
})
