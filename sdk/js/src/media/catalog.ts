import { sdkLog } from '../core/log'
import { isObject } from './internal/json'

export const CATALOG_TRACK_NAME = 'catalog'

const STILL_FRAME_REPEAT_FIELD = 'io.skyway.research.moqt.stillFrameRepeat'
const DATAGRAM_FIELD = 'io.skyway.research.moqt.datagram'
const DRED_FIELD = 'io.skyway.research.moqt.dred'

const MSF_VERSION = 'draft-02'

export type MsfTrack = {
  namespace?: string
  name: string
  packaging: string
  eventType?: string
  role?: string
  isLive: boolean
  label?: string
  codec?: string
  mimeType?: string
  /// A String names a track, a Number a `renderGroup` (draft-ietf-moq-msf-02 §5.2.15).
  depends?: (string | number)[]
  renderGroup?: number
  altGroup?: number
  bitrate?: number
  width?: number
  height?: number
  framerate?: number
  samplerate?: number
  channelConfig?: string
  initRef?: string
}

/// An entry of the catalog `initDataList` (draft-ietf-moq-msf-02 §5.1.7).
export type MsfInitData = {
  id: string
  type: 'inline'
  data: string
}

type MsfCatalog = {
  version?: string
  generatedAt?: number
  isComplete?: boolean
  tracks?: MsfTrack[]
  initDataList?: MsfInitData[]
}

export type CatalogTrackRole = 'video' | 'audio' | 'mediatimeline'

export type MediaCatalogTrack = {
  /// The namespace the track is subscribed under when it is not the catalog's
  /// (draft-ietf-moq-msf-02 §5.2.2), as a `/`-joined tuple.
  namespace?: string
  name: string
  label: string
  packaging?: string
  /// draft-ietf-moq-msf-02 §5.2.6: the type and structure of the records of an
  /// event timeline (§8).
  eventType?: string
  role?: string
  codec?: string
  altGroup?: number
  bitrate?: number
  samplerate?: number
  channelConfig?: string
  width?: number
  height?: number
  /// draft-ietf-moq-msf-02 §5.2.21.
  framerate?: number
  /// Not a draft field: the `io.skyway.research.moqt.stillFrameRepeat` this
  /// SDK lists on a shared screen's or canvas's video, whose still picture it
  /// repeats every this many milliseconds.
  stillFrameRepeat?: number
  /// Not a draft field: the `io.skyway.research.moqt.datagram` this SDK lists
  /// on an audio track whose publisher sends each object in a datagram of its
  /// own (draft-14 §10.3), read object by object.
  datagram?: boolean
  /// Not a draft field: the `io.skyway.research.moqt.dred` this SDK lists on
  /// an Opus audio track whose packets carry Deep REDundancy (DRED, Opus
  /// 1.5), from which a player rebuilds the frames lost before a packet.
  dred?: boolean
  initData?: string
  /// The names of the tracks `depends` refers to, a `renderGroup` resolved to
  /// its tracks (draft-ietf-moq-msf-02 §5.2.15).
  depends?: string[]
  lang?: string
  /// draft-ietf-moq-msf-02 §5.2.8: false when no new objects will be added.
  isLive?: boolean
  /// draft-ietf-moq-msf-02 §5.2.36, in milliseconds; only on a track that is not live.
  trackDuration?: number
}

/// The JSON of an MSF catalog listing `tracks` (draft-ietf-moq-msf-02 §5);
/// publish it on the `CATALOG_TRACK_NAME` track.
export function buildMsfCatalogJson(tracks: MsfTrack[], initDataList: MsfInitData[] = []): string {
  const catalog: MsfCatalog = {
    version: MSF_VERSION,
    generatedAt: Date.now(),
    tracks,
    // Keep after `tracks`: JSON.stringify writes keys in insertion order, and
    // draft-ietf-moq-msf-02 §5.1.7 recommends initDataList follow tracks.
    initDataList: initDataList.length > 0 ? initDataList : undefined
  }
  return JSON.stringify(catalog)
}

function resolveInitData(catalog: unknown, track: Record<string, unknown>): string | undefined {
  const initRef = asString(track.initRef)
  if (!initRef) {
    return undefined
  }
  const initDataList = isObject(catalog) && Array.isArray(catalog.initDataList) ? catalog.initDataList : []
  const entry = initDataList.find((item): item is Record<string, unknown> => isObject(item) && item.id === initRef)
  const data = entry?.type === 'inline' ? asString(entry.data) : undefined
  if (!data) {
    sdkLog(undefined, 'warn', 'moq-wasm::media::catalog', 'initRef names no inline init data, so the track has none', {
      track_name: track.name,
      init_ref: initRef,
      init_data_type: entry?.type
    })
  }
  return data
}

/// One source of a broadcast that has several, such as a camera and a shared
/// screen, named by its video and audio tracks.
export type LiveSource = { video: string; audio?: string }

export function sourceTracks(tracks: MediaCatalogTrack[], source: LiveSource): MediaCatalogTrack[] {
  const named = [source.video, source.audio].flatMap((name) => tracks.find((track) => track.name === name) ?? [])
  const own = tracks.filter(
    (track) =>
      track.packaging !== 'cmaf' &&
      named.some(
        (base) =>
          base.name === track.name ||
          (base.altGroup !== undefined && base.altGroup === track.altGroup && base.role === track.role)
      )
  )
  const cmafNames = new Set(own.map((track) => `${track.name}_cmaf`))
  return [...own, ...tracks.filter((track) => track.packaging === 'cmaf' && cmafNames.has(track.name))]
}

export function mediaTimelineOf(catalog: unknown, trackNames: string[]): MediaCatalogTrack | undefined {
  return extractCatalogTracks(catalog, 'mediatimeline').find(({ depends }) =>
    depends?.some((name) => trackNames.includes(name))
  )
}

export function extractCatalogTracks(catalog: unknown, role?: CatalogTrackRole): MediaCatalogTrack[] {
  const tracks: unknown[] = isObject(catalog) && Array.isArray(catalog.tracks) ? catalog.tracks : []
  return tracks.reduce<MediaCatalogTrack[]>((acc, track) => {
    if (!isObject(track)) {
      return acc
    }
    const name = asString(track.name)
    if (!name) {
      return acc
    }
    const trackRole = asString(track.role)
    if (!matchesRole(role, trackRole, asString(track.packaging), name)) {
      return acc
    }
    acc.push({
      namespace: asString(track.namespace),
      name,
      label: asString(track.label) ?? name,
      packaging: asString(track.packaging),
      eventType: asString(track.eventType),
      role: trackRole,
      codec: asString(track.codec),
      altGroup: asNumber(track.altGroup),
      bitrate: asNumber(track.bitrate),
      samplerate: asNumber(track.samplerate),
      channelConfig: asString(track.channelConfig),
      width: asNumber(track.width),
      height: asNumber(track.height),
      framerate: asNumber(track.framerate),
      stillFrameRepeat: asNumber(track[STILL_FRAME_REPEAT_FIELD]),
      datagram: track[DATAGRAM_FIELD] === true || undefined,
      dred: track[DRED_FIELD] === true || undefined,
      initData: resolveInitData(catalog, track),
      depends: dependencyNames(tracks, track),
      lang: asString(track.lang),
      isLive: typeof track.isLive === 'boolean' ? track.isLive : undefined,
      trackDuration: asNumber(track.trackDuration)
    })
    return acc
  }, [])
}

export function catalogTrackNamespace(track: MediaCatalogTrack, catalogNamespace: string[]): string[] {
  return track.namespace ? track.namespace.split('/') : catalogNamespace
}

/// `catalogTrackNamespace` as one `/`-separated string, to compare two tracks.
export function catalogTrackNamespacePath(track: MediaCatalogTrack, catalogNamespace: string[]): string {
  return catalogTrackNamespace(track, catalogNamespace).join('/')
}

function asString(value: unknown): string | undefined {
  return typeof value === 'string' && value.trim().length > 0 ? value : undefined
}

function dependencyNames(tracks: unknown[], track: Record<string, unknown>): string[] | undefined {
  if (!Array.isArray(track.depends)) {
    return undefined
  }
  return track.depends.flatMap((dependency) => {
    if (typeof dependency === 'string') {
      return [dependency]
    }
    return tracks.flatMap((other) =>
      isObject(other) && other !== track && other.renderGroup === dependency ? (asString(other.name) ?? []) : []
    )
  })
}

function asNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined
}

function matchesRole(
  expectedRole: CatalogTrackRole | undefined,
  trackRole: string | undefined,
  trackPackaging: string | undefined,
  trackName: string
): boolean {
  if (!expectedRole) {
    return true
  }
  /// draft-ietf-moq-msf-02 §7.2 requires the packaging; the role of §5.2.7 is
  /// optional, so either one identifies a media timeline track.
  if (expectedRole === 'mediatimeline') {
    return trackPackaging === 'mediatimeline' || trackRole === 'mediatimeline'
  }
  if (trackPackaging === 'mediatimeline' || trackRole === 'mediatimeline') {
    return false
  }
  if (expectedRole === 'video') {
    return !trackRole || trackRole === 'video'
  }
  return trackRole === 'audio' || trackName === 'audio'
}
