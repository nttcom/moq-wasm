import type { DecodeRequest, DecodeResponse } from './decodeWorker'

/// One decoding worker; `decode` resolves with the frame, or `undefined`
/// when the codestream does not decode.
export class Decoder {
  private readonly worker = new Worker(new URL('./decodeWorker.ts', import.meta.url), { type: 'module' })
  private readonly pending = new Map<number, (response: DecodeResponse) => void>()
  private nextId = 0
  lastDecodeMs = 0

  constructor() {
    this.worker.onmessage = (event: MessageEvent<DecodeResponse>) => {
      this.lastDecodeMs = event.data.decodeMs
      this.pending.get(event.data.id)?.(event.data)
      this.pending.delete(event.data.id)
    }
  }

  get queued(): number {
    return this.pending.size
  }

  decode(payload: Uint8Array, skip = 0): Promise<ImageBitmap | undefined> {
    const id = this.nextId++
    const copy = payload.slice().buffer
    return new Promise((resolve) => {
      this.pending.set(id, (response) => resolve(response.bitmap))
      this.worker.postMessage({ id, payload: copy, skip } satisfies DecodeRequest, [copy])
    })
  }
}

/// Spreads decodes over several workers, each to the least loaded.
export class DecoderPool {
  private readonly decoders: Decoder[]

  constructor(size: number) {
    this.decoders = Array.from({ length: size }, () => new Decoder())
  }

  decode(payload: Uint8Array, skip = 0): Promise<ImageBitmap | undefined> {
    const decoder = this.decoders.reduce((least, decoder) => (decoder.queued < least.queued ? decoder : least))
    return decoder.decode(payload, skip)
  }
}
