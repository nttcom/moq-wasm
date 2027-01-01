/// An ISO/IEC 14496-12 box holding `bodies`.
function box(type: string, ...bodies: Uint8Array[]): Uint8Array {
  const size = bodies.reduce((bytes, body) => bytes + body.byteLength, 8)
  const data = new Uint8Array(size)
  new DataView(data.buffer).setUint32(0, size)
  data.set(new TextEncoder().encode(type), 4)
  let offset = 8
  for (const body of bodies) {
    data.set(body, offset)
    offset += body.byteLength
  }
  return data
}

/// An initialization segment whose track counts `timescale` ticks a second.
export function fmp4InitSegment(timescale: number, version: 0 | 1 = 0): Uint8Array {
  const mdhd = new Uint8Array(version === 1 ? 36 : 24)
  mdhd[0] = version
  new DataView(mdhd.buffer).setUint32(version === 1 ? 20 : 12, timescale)
  return box('moov', box('trak', box('mdia', box('mdhd', mdhd))))
}

/// A fragment decoding at `decodeTime` ticks.
export function fmp4Fragment(decodeTime: bigint, version: 0 | 1 = 1): Uint8Array {
  const tfdt = new Uint8Array(version === 1 ? 12 : 8)
  tfdt[0] = version
  const view = new DataView(tfdt.buffer)
  if (version === 1) {
    view.setBigUint64(4, decodeTime)
  } else {
    view.setUint32(4, Number(decodeTime))
  }
  const mfhd = new Uint8Array(8)
  return box('moof', box('mfhd', mfhd), box('traf', box('tfdt', tfdt)))
}
