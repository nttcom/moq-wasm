import { KeyRing as WasmKeyRing } from '../../pkg/moqt'
import type * as Moqt from '../../pkg/moqt'
import type { MoqSession } from '../core/session'
import { callPage } from './internal/callPage'

const U64_MAX = 0xffff_ffff_ffff_ffffn

/// A track whose encrypted blocks reached 75% of the AEAD limit for `keyId`.
export type KeyRotationNeeded = {
  readonly keyId: bigint
  readonly namespace: string[]
  readonly trackName: string
}

function checkKeyId(keyId: bigint): void {
  if (typeof keyId !== 'bigint') {
    throw new TypeError('key id must be a bigint')
  }
  if (keyId < 0n || keyId > U64_MAX) {
    throw new RangeError(`key id ${keyId} is not a u64`)
  }
}

function checkKey(key: Uint8Array): void {
  if (!(key instanceof Uint8Array)) {
    throw new TypeError('key must be a Uint8Array')
  }
  if (key.byteLength !== 16) {
    throw new RangeError(`key must be 16 bytes, got ${key.byteLength}`)
  }
}

/// End-to-end encryption keys for a broadcast or remote broadcast.
///
/// Create with `KeyRing.withSendKey(keyId, key)` to publish and decrypt, or
/// `KeyRing.receiveOnly()` to decrypt. Rotate by adding the new key on every
/// endpoint before switching the publisher's send key with `setSendKey`; the
/// old key can be removed once no longer needed. Requires MoQT draft-18 and a
/// loaded wasm module (for example after `MoqSession.connect` or `init()`).
export class KeyRing {
  private constructor(private readonly inner: Moqt.KeyRing) {}

  /// Creates a key set whose active send key is `key` (16 bytes) under `keyId`.
  static withSendKey(keyId: bigint, key: Uint8Array): KeyRing {
    checkKeyId(keyId)
    checkKey(key)
    return new KeyRing(WasmKeyRing.withSendKey(keyId, key))
  }

  /// Creates a key set with no send key, for subscribers.
  static receiveOnly(): KeyRing {
    return new KeyRing(WasmKeyRing.receiveOnly())
  }

  /// Adds or replaces a 16-byte decryption key without changing the active send key.
  addKey(keyId: bigint, key: Uint8Array): void {
    checkKeyId(keyId)
    checkKey(key)
    this.inner.addKey(keyId, key)
  }

  /// Switches the active send key to a key already in the set.
  setSendKey(keyId: bigint): void {
    checkKeyId(keyId)
    this.inner.setSendKey(keyId)
  }

  /// Removes a retired key; refuses the active send key.
  removeKey(keyId: bigint): void {
    checkKeyId(keyId)
    this.inner.removeKey(keyId)
  }

  /// Calls `callback` once per track and key when encryption reaches 75% of
  /// the AEAD limit. Returns the function that stops the subscription.
  onKeyRotationNeeded(callback: (event: KeyRotationNeeded) => void): () => void {
    if (typeof callback !== 'function') {
      throw new TypeError('callback must be a function')
    }
    const watch = this.inner.rotationWatch()
    let active = true
    let done = false
    let closed = false
    void (async () => {
      try {
        for (;;) {
          const event = await watch.next()
          if (!event) {
            return
          }
          const rotation: KeyRotationNeeded = {
            keyId: event.keyId,
            namespace: event.namespace,
            trackName: event.trackName
          }
          event.free()
          if (!active) {
            return
          }
          callPage(() => callback(rotation))
        }
      } catch (error) {
        if (active) {
          reportError(error)
        }
      } finally {
        done = true
        watch.free()
      }
    })()
    return () => {
      active = false
      if (!done && !closed) {
        closed = true
        watch.close()
      }
    }
  }

  /** @internal */
  get handle(): Moqt.KeyRing {
    return this.inner
  }
}

/** @internal */
export function keyHandle(keys: KeyRing | undefined): Moqt.KeyRing | undefined {
  if (keys === undefined) {
    return undefined
  }
  if (!(keys instanceof KeyRing)) {
    throw new TypeError('keys must be a KeyRing')
  }
  return keys.handle
}

/** @internal */
export function validateKeyRing(session: MoqSession, keys: KeyRing | undefined): void {
  keyHandle(keys)
  if (keys !== undefined && session.version !== 'draft-18') {
    throw new Error(`end-to-end encryption requires MoQT draft-18; the session negotiated ${session.version}`)
  }
}
