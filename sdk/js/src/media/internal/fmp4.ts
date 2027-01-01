const MICROS_PER_SECOND = 1_000_000n
/// 2001-09-09, in microseconds: a fragment that decodes earlier counts from a
/// start of its own, not from the Unix epoch.
const EARLIEST_WALL_CLOCK_MICROS = 1_000_000_000_000_000n

/// The body of the first box at `path` (ISO/IEC 14496-12 §4.2). Boxes of a
/// 64-bit size, which no init segment or fragment header needs, end the search.
function boxBody(data: Uint8Array, [type, ...inner]: string[]): DataView | undefined {
  const view = new DataView(data.buffer, data.byteOffset, data.byteLength)
  let offset = 0
  while (offset + 8 <= data.byteLength) {
    const size = view.getUint32(offset)
    if (size < 8 || offset + size > data.byteLength) {
      return undefined
    }
    if (String.fromCharCode(...data.subarray(offset + 4, offset + 8)) === type) {
      const body = data.subarray(offset + 8, offset + size)
      return inner.length === 0 ? new DataView(body.buffer, body.byteOffset, body.byteLength) : boxBody(body, inner)
    }
    offset += size
  }
  return undefined
}

/// The ticks per second of the first track of an initialization segment
/// (`mdhd`, ISO/IEC 14496-12 §8.4.2).
export function mediaTimescale(initSegment: Uint8Array): number | undefined {
  const mdhd = boxBody(initSegment, ['moov', 'trak', 'mdia', 'mdhd'])
  const offset = mdhd && mdhd.byteLength > 0 && mdhd.getUint8(0) === 1 ? 20 : 12
  return mdhd && mdhd.byteLength >= offset + 4 ? mdhd.getUint32(offset) || undefined : undefined
}

/// The capture time of a fragment whose decode time (`tfdt`, ISO/IEC 14496-12
/// §8.8.12) is wall-clock, as this SDK's publishers stamp it; `undefined` for
/// any other fragment.
export function fragmentCaptureMicros(fragment: Uint8Array, timescale: number): number | undefined {
  const tfdt = boxBody(fragment, ['moof', 'traf', 'tfdt'])
  if (!tfdt || tfdt.byteLength < 8) {
    return undefined
  }
  const wide = tfdt.getUint8(0) === 1
  if (wide && tfdt.byteLength < 12) {
    return undefined
  }
  const ticks = wide ? tfdt.getBigUint64(4) : BigInt(tfdt.getUint32(4))
  const micros = (ticks * MICROS_PER_SECOND) / BigInt(timescale)
  return micros < EARLIEST_WALL_CLOCK_MICROS ? undefined : Number(micros)
}
