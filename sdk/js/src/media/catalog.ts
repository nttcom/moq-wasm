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

/// A track name with the path of its namespace, as broadcasts repeat names.
export type NamedTrack = { name: string; namespace: string }

export function namedTrack(name: string, track: MediaCatalogTrack, catalogNamespace: string[]): NamedTrack {
  return { name, namespace: catalogTrackNamespacePath(track, catalogNamespace) }
}

export function sameTrack(left: NamedTrack, right: NamedTrack): boolean {
  return left.name === right.name && left.namespace === right.namespace
}

/// A media timeline track, the path of its namespace, and the tracks its
/// `depends` names.
export type CatalogMediaTimeline = { track: MediaCatalogTrack; namespace: string; covers: NamedTrack[] }

/// The first media timeline covering one of `tracks`. Its `depends` is resolved
/// to track objects, as several namespaces of a catalog may repeat a name.
export function mediaTimelineOf(
  catalog: unknown,
  tracks: MediaCatalogTrack[],
  catalogNamespace: string[]
): CatalogMediaTimeline | undefined {
  const named = (track: MediaCatalogTrack) => namedTrack(track.name, track, catalogNamespace)
  const wanted = tracks.map(named)
  const listed = listedTracks(catalog)
  const namedListed = (track: ListedTrack) =>
    named({ name: track.name, label: track.name, namespace: asString(track.namespace) })
  for (const timeline of listed.filter((track) => matchesRole('mediatimeline', track))) {
    const depends: unknown[] = Array.isArray(timeline.depends) ? timeline.depends : []
    const covers = depends.flatMap((dependency) => dependedTracks(listed, timeline, dependency)).map(namedListed)
    if (covers.some((covered) => wanted.some((other) => sameTrack(covered, other)))) {
      const track = mediaCatalogTrack(catalog, listed, timeline)
      return { track, namespace: namedListed(timeline).namespace, covers }
    }
  }
  return undefined
}

/// An entry of the catalog's `tracks` that has a name.
type ListedTrack = Record<string, unknown> & { name: string }

function listedTracks(catalog: unknown): ListedTrack[] {
  const tracks: unknown[] = isObject(catalog) && Array.isArray(catalog.tracks) ? catalog.tracks : []
  return tracks.filter((track): track is ListedTrack => isObject(track) && asString(track.name) !== undefined)
}

/// The tracks one entry of `track`'s `depends` refers to: a String by name, a
/// Number by `renderGroup` (draft-ietf-moq-msf-02 §5.2.15).
function dependedTracks(tracks: ListedTrack[], track: ListedTrack, dependency: unknown): ListedTrack[] {
  const field = typeof dependency === 'string' ? 'name' : 'renderGroup'
  return tracks.filter((other) => other !== track && other[field] === dependency)
}

export function extractCatalogTracks(catalog: unknown, role?: CatalogTrackRole): MediaCatalogTrack[] {
  const tracks = listedTracks(catalog)
  return tracks.filter((track) => matchesRole(role, track)).map((track) => mediaCatalogTrack(catalog, tracks, track))
}

function mediaCatalogTrack(catalog: unknown, tracks: ListedTrack[], track: ListedTrack): MediaCatalogTrack {
  return {
    namespace: asString(track.namespace),
    name: track.name,
    label: asString(track.label) ?? track.name,
    packaging: asString(track.packaging),
    eventType: asString(track.eventType),
    role: asString(track.role),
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
  }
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

function dependencyNames(tracks: ListedTrack[], track: ListedTrack): string[] | undefined {
  if (!Array.isArray(track.depends)) {
    return undefined
  }
  // A name stays even when the catalog lists no track of it.
  return track.depends.flatMap((dependency) =>
    typeof dependency === 'string' ? [dependency] : dependedTracks(tracks, track, dependency).map(({ name }) => name)
  )
}

function asNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined
}

function matchesRole(expectedRole: CatalogTrackRole | undefined, track: ListedTrack): boolean {
  if (!expectedRole) {
    return true
  }
  const trackRole = asString(track.role)
  const trackPackaging = asString(track.packaging)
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
  return trackRole === 'audio' || track.name === 'audio'
}
