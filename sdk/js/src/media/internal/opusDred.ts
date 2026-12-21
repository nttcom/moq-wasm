/// libopus 1.5 with DRED (Deep REDundancy), built with emscripten from
/// sdk/js/opus. The encoder and the decoder are separate modules, each
/// fetched the first time a worker asks for it.

export const OPUS_SAMPLE_RATE = 48_000
/// How far back a publisher's DRED reaches, and how far back a player rebuilds
/// the frames lost before a packet from it: a player cannot use redundancy
/// that reaches further back than this. At 64 kbps with in-band FEC and 20%
/// loss, libopus reaches 95 ms back for this.
export const DRED_DURATION_MS = 100
/// 120 ms, the longest an Opus packet decodes to.
const MAX_FRAME_SAMPLES = 5_760
const MAX_PACKET_BYTES = 1_500
const ENOSYS = 52

type OpusExports = {
  memory: WebAssembly.Memory
  _initialize(): void
  malloc(size: number): number
  free(pointer: number): void
}

type EncoderExports = OpusExports & {
  dred_encoder_create(channels: number, bitrate: number, dredDuration10ms: number, packetLossPercent: number): number
  dred_encoder_encode(encoder: number, pcm: number, frameSize: number, packet: number, maxBytes: number): number
  dred_encoder_destroy(encoder: number): void
}

type DecoderExports = OpusExports & {
  dred_decoder_create(channels: number): number
  dred_decoder_destroy(decoder: number): void
  dred_packet_samples(packet: number, length: number): number
  dred_packet_has_lbrr(packet: number, length: number): number
  dred_decoder_decode(decoder: number, packet: number, length: number, pcm: number, maxFrameSize: number): number
  dred_decoder_decode_fec(decoder: number, packet: number, length: number, pcm: number, frameSize: number): number
  dred_decoder_conceal(decoder: number, pcm: number, frameSize: number): number
  dred_decoder_parse(decoder: number, packet: number, length: number): number
  dred_decoder_recover(decoder: number, offset: number, pcm: number, frameSize: number): number
}

/// libopus writes to stderr only on internal errors, which the modules do not
/// surface; memory growth needs no notice since every view is made per call.
const IMPORTS = {
  env: { emscripten_notify_memory_growth: () => {} },
  wasi_snapshot_preview1: { fd_close: () => ENOSYS, fd_write: () => ENOSYS, fd_seek: () => ENOSYS }
}

export async function instantiateOpus<Exports extends OpusExports>(bytes: BufferSource): Promise<Exports> {
  const { instance } = await WebAssembly.instantiate(bytes, IMPORTS)
  const exports = instance.exports as unknown as Exports
  exports._initialize()
  return exports
}

let encoderModule: Promise<EncoderExports> | undefined
let decoderModule: Promise<DecoderExports> | undefined

export function loadDredEncoderModule(): Promise<EncoderExports> {
  encoderModule ??= fetchModule<EncoderExports>(new URL('../../../opus/opus_dred_encoder.wasm', import.meta.url)).catch(
    (error: unknown) => {
      encoderModule = undefined
      throw error
    }
  )
  return encoderModule
}

export function loadDredDecoderModule(): Promise<DecoderExports> {
  decoderModule ??= fetchModule<DecoderExports>(new URL('../../../opus/opus_dred_decoder.wasm', import.meta.url)).catch(
    (error: unknown) => {
      decoderModule = undefined
      throw error
    }
  )
  return decoderModule
}

async function fetchModule<Exports extends OpusExports>(url: URL): Promise<Exports> {
  const response = await fetch(url)
  if (!response.ok) {
    throw new Error(`${url.pathname.split('/').pop()}: HTTP ${response.status}`)
  }
  return instantiateOpus<Exports>(await response.arrayBuffer())
}

export type DredEncoderOptions = {
  bitrate: number
  /// How far back each packet's redundancy reaches, in 10 ms steps.
  dredDurationMs: number
  /// The loss the encoder plans for; libopus gives DRED no bits at 0.
  packetLossPercent: number
}

function allocate(opus: OpusExports, size: number): number {
  const pointer = opus.malloc(size)
  if (pointer === 0) {
    throw new Error(`opus malloc failed for ${size} bytes`)
  }
  return pointer
}

export class DredEncoder {
  private readonly encoder: number
  private readonly pcm: number
  private readonly packet: number
  private closed = false

  constructor(
    private readonly opus: EncoderExports,
    readonly channels: number,
    options: DredEncoderOptions
  ) {
    const encoder = opus.dred_encoder_create(
      channels,
      options.bitrate,
      Math.round(options.dredDurationMs / 10),
      options.packetLossPercent
    )
    if (encoder === 0) {
      throw new Error(`opus_encoder_create failed for ${channels} channels`)
    }
    let pcm: number
    try {
      pcm = allocate(opus, MAX_FRAME_SAMPLES * channels * Float32Array.BYTES_PER_ELEMENT)
    } catch (error) {
      opus.dred_encoder_destroy(encoder)
      throw error
    }
    let packet: number
    try {
      packet = allocate(opus, MAX_PACKET_BYTES)
    } catch (error) {
      opus.free(pcm)
      opus.dred_encoder_destroy(encoder)
      throw error
    }
    this.encoder = encoder
    this.pcm = pcm
    this.packet = packet
  }

  /// Encodes one frame of interleaved 48 kHz samples, at most 120 ms.
  encode(pcm: Float32Array): Uint8Array {
    this.checkOpen()
    if (pcm.length > MAX_FRAME_SAMPLES * this.channels) {
      throw new Error(`an Opus frame holds at most ${MAX_FRAME_SAMPLES} samples per channel`)
    }
    new Float32Array(this.opus.memory.buffer, this.pcm, pcm.length).set(pcm)
    const length = this.opus.dred_encoder_encode(
      this.encoder,
      this.pcm,
      pcm.length / this.channels,
      this.packet,
      MAX_PACKET_BYTES
    )
    if (length < 0) {
      throw new Error(`opus_encode_float failed: ${length}`)
    }
    return new Uint8Array(this.opus.memory.buffer, this.packet, length).slice()
  }

  close(): void {
    if (this.closed) {
      return
    }
    this.closed = true
    this.opus.dred_encoder_destroy(this.encoder)
    this.opus.free(this.pcm)
    this.opus.free(this.packet)
  }

  private checkOpen(): void {
    if (this.closed) {
      throw new Error('the DRED encoder is closed')
    }
  }
}

/// Decodes one stream. Every call that writes samples returns them
/// interleaved, `channels` per sample, and throws on a libopus error.
export class DredDecoder {
  private readonly decoder: number
  private readonly pcm: number
  private readonly packet: number
  private closed = false

  constructor(
    private readonly opus: DecoderExports,
    readonly channels: number
  ) {
    const decoder = opus.dred_decoder_create(channels)
    if (decoder === 0) {
      throw new Error(`opus_decoder_create failed for ${channels} channels`)
    }
    let pcm: number
    try {
      pcm = allocate(opus, MAX_FRAME_SAMPLES * channels * Float32Array.BYTES_PER_ELEMENT)
    } catch (error) {
      opus.dred_decoder_destroy(decoder)
      throw error
    }
    let packet: number
    try {
      packet = allocate(opus, MAX_PACKET_BYTES)
    } catch (error) {
      opus.free(pcm)
      opus.dred_decoder_destroy(decoder)
      throw error
    }
    this.decoder = decoder
    this.pcm = pcm
    this.packet = packet
  }

  /// Samples per channel `packet` decodes to.
  packetSamples(packet: Uint8Array): number {
    return this.checked('opus_packet_get_nb_samples', this.opus.dred_packet_samples(this.packet, this.write(packet)))
  }

  decode(packet: Uint8Array): Float32Array<ArrayBuffer> {
    const length = this.write(packet)
    return this.samples(
      'opus_decode_float',
      this.opus.dred_decoder_decode(this.decoder, this.packet, length, this.pcm, MAX_FRAME_SAMPLES)
    )
  }

  /// Whether `packet` carries in-band FEC (LBRR) for the frame before it.
  hasLbrr(packet: Uint8Array): boolean {
    const result = this.checked('opus_packet_has_lbrr', this.opus.dred_packet_has_lbrr(this.packet, this.write(packet)))
    return result === 1
  }

  /// Decodes the frame of `frameSize` samples per channel just before
  /// `packet` from its LBRR (in-band FEC). `frameSize` must be at most 120 ms
  /// of 48 kHz samples, the buffer libopus writes.
  decodeFec(packet: Uint8Array, frameSize: number): Float32Array<ArrayBuffer> {
    this.checkOpen()
    this.checkFrameSize(frameSize)
    const length = this.write(packet)
    return this.samples(
      'opus_decode_float',
      this.opus.dred_decoder_decode_fec(this.decoder, this.packet, length, this.pcm, frameSize)
    )
  }

  /// Packet loss concealment for a frame of `frameSize` samples per channel.
  conceal(frameSize: number): Float32Array<ArrayBuffer> {
    this.checkOpen()
    this.checkFrameSize(frameSize)
    return this.samples('opus_decode_float', this.opus.dred_decoder_conceal(this.decoder, this.pcm, frameSize))
  }

  /// Reads the DRED in `packet` and returns how many samples per channel
  /// before the packet it reaches, 0 when the packet carries none.
  parse(packet: Uint8Array): number {
    const length = this.write(packet)
    return this.opus.dred_decoder_parse(this.decoder, this.packet, length)
  }

  /// Decodes the frame of `frameSize` samples per channel that starts
  /// `offset` samples before the packet `parse` read last, from its DRED.
  recover(offset: number, frameSize: number): Float32Array<ArrayBuffer> {
    this.checkOpen()
    this.checkFrameSize(frameSize)
    return this.samples(
      'opus_decoder_dred_decode_float',
      this.opus.dred_decoder_recover(this.decoder, offset, this.pcm, frameSize)
    )
  }

  close(): void {
    if (this.closed) {
      return
    }
    this.closed = true
    this.opus.dred_decoder_destroy(this.decoder)
    this.opus.free(this.pcm)
    this.opus.free(this.packet)
  }

  private write(packet: Uint8Array): number {
    this.checkOpen()
    if (packet.length > MAX_PACKET_BYTES) {
      throw new Error(`an Opus packet of ${packet.length} bytes is over ${MAX_PACKET_BYTES}`)
    }
    new Uint8Array(this.opus.memory.buffer, this.packet, packet.length).set(packet)
    return packet.length
  }

  private samples(call: string, frameSize: number): Float32Array<ArrayBuffer> {
    this.checkOpen()
    const length = this.checked(call, frameSize) * this.channels
    return new Float32Array(this.opus.memory.buffer, this.pcm, length).slice()
  }

  private checked(call: string, result: number): number {
    if (result < 0) {
      throw new Error(`${call} failed: ${result}`)
    }
    return result
  }

  private checkOpen(): void {
    if (this.closed) {
      throw new Error('the DRED decoder is closed')
    }
  }

  private checkFrameSize(frameSize: number): void {
    if (!Number.isInteger(frameSize) || frameSize < 1 || frameSize > MAX_FRAME_SAMPLES) {
      throw new RangeError(`an Opus frame holds 1 to ${MAX_FRAME_SAMPLES} samples per channel, got ${frameSize}`)
    }
  }
}
