/// What a publisher sends for a 20 ms frame while its microphone is silent:
/// a DTX packet (RFC 6716 §2.1.9), the frame's TOC byte with no frame data.
/// Between two of them it sends nothing, which a receiver plays as silence and
/// does not count as lost audio.
const DTX_MAX_BYTES = 2
const TOC_FRAME_COUNT_MASK = 0x03

/// libopus also codes no audio in a packet of a TOC byte and one more.
export function isOpusSilence(codec: string | undefined, payloadLength: number): boolean {
  return codec === 'opus' && payloadLength > 0 && payloadLength <= DTX_MAX_BYTES
}

/// The silent packet of the same mode, bandwidth and frame duration as `packet`.
export function opusSilenceLike(packet: Uint8Array): Uint8Array<ArrayBuffer> {
  return Uint8Array.of(packet[0] & ~TOC_FRAME_COUNT_MASK)
}
