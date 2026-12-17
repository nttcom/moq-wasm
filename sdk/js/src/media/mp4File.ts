import type { Mp4Broadcast, Mp4Index, Mp4SampleTable } from '../../pkg/moqt'
import { loadMoqt } from '../core/init'
import type { MoqSession } from '../core/session'

const ATOM_HEADER_PROBE_LENGTH = 16
const MIN_ATOM_HEADER_LENGTH = 8
const AUDIO_SAMPLE_KIND = 1

export type Mp4VideoInfo = { codec: string; width: number; height: number }
export type Mp4AudioInfo = { codec: string; sampleRate: number; channels: number }

type SampleColumns = {
  kind: Uint8Array
  offset: Float64Array
  size: Uint32Array
  dtsMicros: Float64Array
  ptsMicros: Float64Array
  sync: Uint8Array
}

type MoqtModule = Awaited<ReturnType<typeof loadMoqt>>

let openWithModule!: (file: Blob, moqt: MoqtModule) => Promise<Mp4File>

/// A progressive MP4 file opened for `Mp4Broadcast`. It owns the wasm sample
/// index and reads sample payloads from the Blob on demand; call `free()` when
/// done.
export class Mp4File {
  /// The H.264 video and optional audio track the file declares.
  readonly video: Mp4VideoInfo
  readonly audio: Mp4AudioInfo | undefined
  /// The earliest presentation time among the samples, in microseconds.
  readonly firstPresentationMicros: number
  /// The earliest decode time among the samples, in microseconds.
  readonly firstDecodeMicros: number
  /// The largest lead of a sample's presentation time over its decode time,
  /// the delay after which a live encoder with B-frames emits it.
  readonly reorderDelayMicros: number
  /// From the earliest presentation time to the latest sample end.
  readonly durationMicros: number

  private index: Mp4Index | undefined

  private constructor(
    private readonly file: Blob,
    index: Mp4Index,
    private readonly samples: SampleColumns,
    video: Mp4VideoInfo,
    audio: Mp4AudioInfo | undefined
  ) {
    this.index = index
    this.video = video
    this.audio = audio
    this.firstPresentationMicros = samples.ptsMicros.reduce((earliest, pts) => Math.min(earliest, pts), Infinity)
    this.firstDecodeMicros = samples.dtsMicros.reduce((earliest, dts) => Math.min(earliest, dts), Infinity)
    this.reorderDelayMicros = index.reorderDelayMicros()
    this.durationMicros = index.durationMicros()
  }

  static {
    openWithModule = async (file, moqt) => {
      let index: Mp4Index | undefined
      try {
        index = new moqt.Mp4Index(await readMoovAtom(file, moqt), file.size)
        const video = copyVideoTrack(index)
        const audio = copyAudioTrack(index)
        const samples = readSampleColumns(index.samples())
        return new Mp4File(file, index, samples, video, audio)
      } catch (error) {
        index?.free()
        throw error
      }
    }
  }

  get sampleCount(): number {
    return this.samples.size.length
  }

  isAudioSample(index: number): boolean {
    return this.samples.kind[index] === AUDIO_SAMPLE_KIND
  }

  isSyncSample(index: number): boolean {
    return this.samples.sync[index] === 1
  }

  sampleDtsMicros(index: number): number {
    return this.samples.dtsMicros[index]
  }

  samplePtsMicros(index: number): number {
    return this.samples.ptsMicros[index]
  }

  /// The sample's bytes from the Blob, converted from AVCC to Annex B for video.
  async readSamplePayload(index: number): Promise<Uint8Array> {
    const mp4 = this.requireIndex()
    const offset = this.samples.offset[index]
    const data = new Uint8Array(await this.file.slice(offset, offset + this.samples.size[index]).arrayBuffer())
    if (this.isAudioSample(index)) {
      return data
    }
    return mp4.annexBVideoSample(data, this.isSyncSample(index))
  }

  /// A publisher of this file's samples on `session`.
  mp4Broadcast(session: MoqSession, namespace: string[]): Mp4Broadcast {
    return session.mp4Broadcast(namespace, this.requireIndex())
  }

  /// Releases the wasm sample index. Further calls throw; repeated calls do nothing.
  free(): void {
    this.index?.free()
    this.index = undefined
  }

  [Symbol.dispose](): void {
    this.free()
  }

  private requireIndex(): Mp4Index {
    if (!this.index) {
      throw new Error('the MP4 file is released')
    }
    return this.index
  }
}

/// Opens the progressive MP4 `file`: reads only the atom headers and the
/// `moov` atom through Blob slices, then the samples on demand.
export async function openMp4(file: Blob): Promise<Mp4File> {
  return openWithModule(file, await loadMoqt())
}

/** @internal */
export function openMp4WithModule(file: Blob, moqt: MoqtModule): Promise<Mp4File> {
  return openWithModule(file, moqt)
}

async function readMoovAtom(file: Blob, moqt: MoqtModule): Promise<Uint8Array> {
  let offset = 0
  while (offset + MIN_ATOM_HEADER_LENGTH <= file.size) {
    const remaining = file.size - offset
    const probeEnd = offset + Math.min(ATOM_HEADER_PROBE_LENGTH, remaining)
    const header = moqt.parseMp4AtomHeader(new Uint8Array(await file.slice(offset, probeEnd).arrayBuffer()), remaining)
    try {
      if (header.kind === 'moov') {
        return new Uint8Array(await file.slice(offset, offset + header.size).arrayBuffer())
      }
      offset += header.size
    } finally {
      header.free()
    }
  }
  throw new Error('the file has no moov atom')
}

function copyVideoTrack(index: Mp4Index): Mp4VideoInfo {
  const track = index.video()
  if (!track) {
    throw new Error('the file has no H.264 video track')
  }
  try {
    return { codec: track.codec, width: track.width, height: track.height }
  } finally {
    track.free()
  }
}

function copyAudioTrack(index: Mp4Index): Mp4AudioInfo | undefined {
  const track = index.audio()
  if (!track) {
    return undefined
  }
  try {
    return { codec: track.codec, sampleRate: track.sampleRate, channels: track.channels }
  } finally {
    track.free()
  }
}

/// The columns of `Mp4SampleTable` are copied out of wasm memory on every
/// access, so they are read once.
function readSampleColumns(table: Mp4SampleTable): SampleColumns {
  try {
    return {
      kind: table.kind,
      offset: table.offset,
      size: table.size,
      dtsMicros: table.dtsMicros,
      ptsMicros: table.ptsMicros,
      sync: table.sync
    }
  } finally {
    table.free()
  }
}
