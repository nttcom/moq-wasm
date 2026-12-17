import { expect, test } from '@playwright/test'
import { openMp4WithModule } from './mp4File'

type MoqtModule = Parameters<typeof openMp4WithModule>[1]

class TrackedBlob extends Blob {
  readonly reads: [number, number][] = []
  fail: ((start: number, end: number) => boolean) | undefined

  override slice(start?: number, end?: number, contentType?: string): Blob {
    const from = start ?? 0
    const to = end ?? this.size
    this.reads.push([from, to])
    if (this.fail?.(from, to)) {
      throw new Error('blob read failed')
    }
    return super.slice(from, to, contentType)
  }
}

class FakeHeader {
  freed = 0
  constructor(
    readonly kind: string,
    readonly size: number,
    readonly headerLength: number
  ) {}
  free(): void {
    this.freed += 1
  }
}

type HeaderPreset = { kind: string; size: number; headerLength: number } | { error: string }

type Descriptor = {
  video: { codec: string; width: number; height: number } | null
  audio: { codec: string; sampleRate: number; channels: number } | null
  samples: {
    kind: number[]
    offset: number[]
    size: number[]
    dtsMicros: number[]
    ptsMicros: number[]
    sync: number[]
  }
  reorderDelayMicros: number
  durationMicros: number
}

const DESCRIPTOR: Descriptor = {
  video: { codec: 'avc1.640028', width: 320, height: 180 },
  audio: { codec: 'mp4a.40.2', sampleRate: 48_000, channels: 1 },
  samples: {
    kind: [0, 1, 0],
    offset: [512, 516, 518],
    size: [4, 2, 3],
    dtsMicros: [0, 1_000, 2_000],
    ptsMicros: [0, 1_500, 2_000],
    sync: [1, 0, 0]
  },
  reorderDelayMicros: 500,
  durationMicros: 3_000
}

type FakeTrack = { freed: number; free(): void }

function createMoqt(options: { failTable?: boolean; headers?: HeaderPreset[] } = {}) {
  const headers = [...(options.headers ?? [])]
  const state = {
    headers: [] as FakeHeader[],
    indices: [] as FakeIndex[],
    videoTracks: [] as FakeTrack[],
    audioTracks: [] as FakeTrack[],
    tables: { freed: 0, created: 0 },
    annexCalls: [] as { bytes: number[]; sync: boolean }[]
  }

  class FakeIndex {
    freed = 0
    private readonly descriptor: Descriptor

    constructor(
      moov: Uint8Array,
      readonly fileSize: number
    ) {
      const start = moov.indexOf(0x7b)
      const end = moov.lastIndexOf(0x7d)
      this.descriptor = JSON.parse(new TextDecoder().decode(moov.subarray(start, end + 1))) as Descriptor
      state.indices.push(this)
    }

    video(): FakeTrack | undefined {
      if (!this.descriptor.video) {
        return undefined
      }
      const info = this.descriptor.video
      const track: FakeTrack = {
        ...info,
        freed: 0,
        free() {
          track.freed += 1
        }
      }
      state.videoTracks.push(track)
      return track
    }

    audio(): FakeTrack | undefined {
      if (!this.descriptor.audio) {
        return undefined
      }
      const info = this.descriptor.audio
      const track: FakeTrack = {
        ...info,
        freed: 0,
        free() {
          track.freed += 1
        }
      }
      state.audioTracks.push(track)
      return track
    }

    samples(): unknown {
      state.tables.created += 1
      const columns = this.descriptor.samples
      const table = {
        get kind() {
          return Uint8Array.from(columns.kind)
        },
        get offset() {
          return Float64Array.from(columns.offset)
        },
        get size() {
          if (options.failTable) {
            throw new Error('sample table failed')
          }
          return Uint32Array.from(columns.size)
        },
        get dtsMicros() {
          return Float64Array.from(columns.dtsMicros)
        },
        get ptsMicros() {
          return Float64Array.from(columns.ptsMicros)
        },
        get sync() {
          return Uint8Array.from(columns.sync)
        },
        free() {
          state.tables.freed += 1
        }
      }
      return table
    }

    reorderDelayMicros(): number {
      return this.descriptor.reorderDelayMicros
    }

    durationMicros(): number {
      return this.descriptor.durationMicros
    }

    annexBVideoSample(avcc: Uint8Array, sync: boolean): Uint8Array {
      state.annexCalls.push({ bytes: [...avcc], sync })
      return Uint8Array.from([...avcc, sync ? 1 : 0])
    }

    free(): void {
      this.freed += 1
    }
  }

  function parseMp4AtomHeader(): FakeHeader {
    const preset = headers.shift()
    if (!preset) {
      throw new Error('no preset atom header')
    }
    if ('error' in preset) {
      throw new Error(preset.error)
    }
    const header = new FakeHeader(preset.kind, preset.size, preset.headerLength)
    state.headers.push(header)
    return header
  }

  return {
    state,
    module: {
      parseMp4AtomHeader,
      Mp4Index: FakeIndex
    } as unknown as MoqtModule
  }
}

const encode = (text: string) => new TextEncoder().encode(text)
const concat = (...parts: Uint8Array[]) => {
  const out = new Uint8Array(parts.reduce((length, part) => length + part.byteLength, 0))
  let offset = 0
  for (const part of parts) {
    out.set(part, offset)
    offset += part.byteLength
  }
  return out
}

function atom(kind: string, payload: Uint8Array, form: 'ordinary' | 'extended' | 'zero' = 'ordinary'): Uint8Array {
  if (form === 'extended') {
    const header = new Uint8Array(16)
    const view = new DataView(header.buffer)
    view.setUint32(0, 1)
    header.set(encode(kind), 4)
    view.setBigUint64(8, BigInt(16 + payload.byteLength))
    return concat(header, payload)
  }
  const header = new Uint8Array(8)
  const view = new DataView(header.buffer)
  view.setUint32(0, form === 'zero' ? 0 : 8 + payload.byteLength)
  header.set(encode(kind), 4)
  return concat(header, payload)
}

function mp4File(
  descriptor: Descriptor = DESCRIPTOR,
  moovForm: 'ordinary' | 'extended' | 'zero' = 'ordinary'
): { file: TrackedBlob; headers: HeaderPreset[] } {
  const ftyp = atom('ftyp', new Uint8Array(8))
  const moov = atom('moov', encode(JSON.stringify(descriptor)), moovForm)
  const padding = new Uint8Array(700)
  const bytes = moovForm === 'zero' ? concat(ftyp, moov, padding) : concat(ftyp, moov, atom('mdat', padding))
  bytes.set([120, 121, 122, 123], 512)
  bytes.set([130, 131], 516)
  bytes.set([140, 141, 142], 518)
  const file = new TrackedBlob([bytes])
  return {
    file,
    headers: [
      { kind: 'ftyp', size: ftyp.byteLength, headerLength: 8 },
      {
        kind: 'moov',
        size: moovForm === 'zero' ? file.size - ftyp.byteLength : moov.byteLength,
        headerLength: moovForm === 'extended' ? 16 : 8
      }
    ]
  }
}

test('opens a progressive MP4 with sparse reads and reads its samples on demand', async () => {
  // Arrange
  const { file, headers } = mp4File()
  const { state, module } = createMoqt({ headers })

  // Act
  const media = await openMp4WithModule(file, module)

  // Assert: metadata comes from the moov atom, read with header probes and a single moov slice
  expect(media.video).toEqual(DESCRIPTOR.video)
  expect(media.audio).toEqual(DESCRIPTOR.audio)
  expect(media.sampleCount).toBe(3)
  expect([media.sampleDtsMicros(0), media.sampleDtsMicros(2)]).toEqual([0, 2_000])
  expect([media.samplePtsMicros(1), media.samplePtsMicros(2)]).toEqual([1_500, 2_000])
  expect([0, 1, 2].map((index) => media.isAudioSample(index))).toEqual([false, true, false])
  expect([0, 1, 2].map((index) => media.isSyncSample(index))).toEqual([true, false, false])
  expect([media.firstPresentationMicros, media.firstDecodeMicros]).toEqual([0, 0])
  expect([media.reorderDelayMicros, media.durationMicros]).toEqual([500, 3_000])
  expect(state.indices).toHaveLength(1)
  expect(state.headers.slice(0, 2).map((header) => header.kind)).toEqual(['ftyp', 'moov'])
  expect(state.headers.every((header) => header.freed === 1)).toBe(true)
  expect(file.reads.slice(0, 3)).toEqual([
    [0, 16],
    [16, 32],
    [16, 16 + atom('moov', encode(JSON.stringify(DESCRIPTOR))).byteLength]
  ])
  expect(file.reads.some(([start, end]) => end - start === file.size)).toBe(false)

  // Act: read a keyframe video sample, an audio sample, and a non-sync video sample
  const firstReads = file.reads.length
  const keyframe = await media.readSamplePayload(0)
  const audio = await media.readSamplePayload(1)
  const delta = await media.readSamplePayload(2)

  // Assert: each slice is just the sample, video goes through Annex B conversion, audio does not
  expect([...keyframe]).toEqual([120, 121, 122, 123, 1])
  expect([...audio]).toEqual([130, 131])
  expect([...delta]).toEqual([140, 141, 142, 0])
  expect(state.annexCalls).toEqual([
    { bytes: [120, 121, 122, 123], sync: true },
    { bytes: [140, 141, 142], sync: false }
  ])
  expect(file.reads.slice(firstReads)).toEqual([
    [512, 516],
    [516, 518],
    [518, 521]
  ])

  // Act: hand the index to a broadcast and release it
  const namespace = ['room', 'alice']
  const broadcast = media.mp4Broadcast(
    { mp4Broadcast: (calledNamespace: string[], index: object) => ({ calledNamespace, index }) } as never,
    namespace
  ) as unknown as { calledNamespace: string[]; index: object }
  expect(broadcast.calledNamespace).toBe(namespace)
  expect(broadcast.index).toBe(state.indices[0])

  // Act: free twice, then try to use the released file
  media.free()
  media.free()
  const afterFree = await media.readSamplePayload(1).catch((error: unknown) => error)
  const broadcastAfterFree = (() => {
    try {
      media.mp4Broadcast({} as never, namespace)
    } catch (error) {
      return error
    }
  })()

  // Assert
  expect(state.indices[0].freed).toBe(1)
  expect(state.videoTracks[0].freed).toBe(1)
  expect(state.audioTracks[0].freed).toBe(1)
  expect(state.tables.freed).toBe(1)
  expect(afterFree).toBeInstanceOf(Error)
  expect((afterFree as Error).message).toContain('released')
  expect(broadcastAfterFree).toBeInstanceOf(Error)
})

for (const form of ['extended', 'zero'] as const) {
  test(`opens a moov atom with a ${form} size`, async () => {
    // Arrange
    const { file, headers } = mp4File(DESCRIPTOR, form)
    const { state, module } = createMoqt({ headers })

    // Act
    const media = await openMp4WithModule(file, module)

    // Assert
    expect(media.sampleCount).toBe(3)
    expect(state.headers.map((header) => [header.kind, header.headerLength])).toEqual([
      ['ftyp', 8],
      ['moov', form === 'extended' ? 16 : 8]
    ])
    expect(state.headers.every((header) => header.freed === 1)).toBe(true)
    media.free()
  })
}

test('a failed header parse, a missing moov atom, and a failed read reject with cleanup', async () => {
  // Arrange: the parser rejects the second header
  const { module } = createMoqt({
    headers: [{ kind: 'ftyp', size: 16, headerLength: 8 }, { error: 'atom moov size 24 passes the 8-byte end' }]
  })
  const truncated = new TrackedBlob([
    concat(atom('ftyp', new Uint8Array(8)), new Uint8Array([0, 0, 0, 24, ...encode('moov')])).buffer as ArrayBuffer
  ])

  // Act / Assert
  await expect(openMp4WithModule(truncated, module)).rejects.toThrow('passes the 8-byte end')

  // Arrange: no moov atom at all
  const { state: noMoovState, module: noMoovModule } = createMoqt({
    headers: [
      { kind: 'ftyp', size: 16, headerLength: 8 },
      { kind: 'mdat', size: 16, headerLength: 8 }
    ]
  })
  const noMoov = new TrackedBlob([
    concat(atom('ftyp', new Uint8Array(8)), atom('mdat', new Uint8Array(8))).buffer as ArrayBuffer
  ])

  // Act / Assert
  await expect(openMp4WithModule(noMoov, noMoovModule)).rejects.toThrow('no moov atom')
  expect(noMoovState.headers.every((header) => header.freed === 1)).toBe(true)

  // Arrange: the moov slice fails after its header was parsed
  const { file: failing, headers: failingHeaders } = mp4File()
  const { state: failedReadState, module: failedReadModule } = createMoqt({ headers: failingHeaders })
  failing.fail = (start, end) => start > 0 && end - start > 16

  // Act / Assert
  await expect(openMp4WithModule(failing, failedReadModule)).rejects.toThrow('blob read failed')
  expect(failedReadState.headers.every((header) => header.freed === 1)).toBe(true)
})

test('failure while indexing or opening the track frees the wasm objects already created', async () => {
  // Arrange: no video track
  const { file: noVideo, headers: noVideoHeaders } = mp4File({ ...DESCRIPTOR, video: null })
  const { state: noVideoState, module: noVideoModule } = createMoqt({ headers: noVideoHeaders })

  // Act
  await expect(openMp4WithModule(noVideo, noVideoModule)).rejects.toThrow('no H.264 video track')

  // Assert
  expect(noVideoState.indices[0].freed).toBe(1)
  expect(noVideoState.tables.created).toBe(0)

  // Arrange: the sample table getter fails after both tracks were copied
  const { file: tableFile, headers: tableHeaders } = mp4File()
  const { state: failedTableState, module: failedTableModule } = createMoqt({
    failTable: true,
    headers: tableHeaders
  })

  // Act
  await expect(openMp4WithModule(tableFile, failedTableModule)).rejects.toThrow('sample table failed')

  // Assert
  expect(failedTableState.indices[0].freed).toBe(1)
  expect(failedTableState.videoTracks[0].freed).toBe(1)
  expect(failedTableState.audioTracks[0].freed).toBe(1)
  expect(failedTableState.tables).toEqual({ created: 1, freed: 1 })
})

test('a video-only file has no audio track', async () => {
  // Arrange
  const { file, headers } = mp4File({ ...DESCRIPTOR, audio: null })
  const { module } = createMoqt({ headers })
  const media = await openMp4WithModule(file, module)

  // Act / Assert
  expect(media.audio).toBeUndefined()
  media.free()
})
