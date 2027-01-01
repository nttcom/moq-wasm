import { CATALOG_TRACK_NAME, type LiveSource, type MediaCatalogTrack } from './catalog'

const AUDIO_SUFFIX = '_audio'
const TIMELINE_SUFFIX = '_timeline'
const DERIVED_SUFFIXES = [AUDIO_SUFFIX, '_cmaf', TIMELINE_SUFFIX]
export const CHAT_TRACK_NAME = 'chat'
const DEFAULT_VIDEO_TRACK = 'video'
const DEFAULT_AUDIO_TRACK = 'audio'

export function audioTrackName(source: string): string {
  return `${source}${AUDIO_SUFFIX}`
}

export function sourceTrackNames(name: string, renditions: string[]): string[] {
  return [name, audioTrackName(name), ...renditions.map((rendition) => `${name}_${rendition}`)]
}

export function rejectedName(name: string, trackNames: string[], taken: Set<string>): string | undefined {
  if (name === '') {
    return 'it is empty'
  }
  if (name === CATALOG_TRACK_NAME || name === CHAT_TRACK_NAME) {
    return 'the broadcast lists a track of that name'
  }
  if (DERIVED_SUFFIXES.some((suffix) => name.endsWith(suffix))) {
    return `it ends in ${DERIVED_SUFFIXES.join(', ')}`
  }
  if (trackNames.some((track) => taken.has(track))) {
    return 'the broadcast already publishes a track of that name'
  }
  return undefined
}

export type CatalogSource = { name: string; label: string; video?: string; audio?: string }

export function catalogSources(
  video: MediaCatalogTrack[],
  audio: MediaCatalogTrack[],
  timelines: MediaCatalogTrack[]
): CatalogSource[] {
  const sources = new Map<string, CatalogSource>()
  const videoGroups = altGroups(video)
  const videoNames = new Set(videoGroups.map((group) => shortestName(group).name))
  const namedByAudioOnly = audio.map((track) => audioSourceName(track.name)).filter((name) => !videoNames.has(name))
  for (const group of videoGroups) {
    const base = shortestName(group)
    const name =
      timelineSourceName(timelines, base.name) ??
      namedByAudioOnly.find((other) => base.name.startsWith(`${other}_`)) ??
      base.name
    if (!sources.has(name)) {
      sources.set(name, { name, label: base.label, video: base.name })
    }
  }
  for (const group of altGroups(audio)) {
    const owner = group.find((track) => sources.has(audioSourceName(track.name))) ?? shortestName(group)
    const name = audioSourceName(owner.name)
    const source = sources.get(name) ?? { name, label: owner.label }
    source.audio ??= owner.name
    sources.set(name, source)
  }
  return [...sources.values()]
}

export function liveSource(source: CatalogSource): LiveSource {
  return {
    video: source.video ?? source.name,
    audio: source.audio ?? (source.name === DEFAULT_VIDEO_TRACK ? DEFAULT_AUDIO_TRACK : audioTrackName(source.name))
  }
}

function timelineSourceName(timelines: MediaCatalogTrack[], track: string): string | undefined {
  const timeline = timelines.find(({ name, depends }) => name.endsWith(TIMELINE_SUFFIX) && depends?.includes(track))
  return timeline?.name.slice(0, -TIMELINE_SUFFIX.length)
}

function audioSourceName(track: string): string {
  if (track === DEFAULT_AUDIO_TRACK) {
    return DEFAULT_VIDEO_TRACK
  }
  return track.endsWith(AUDIO_SUFFIX) ? track.slice(0, -AUDIO_SUFFIX.length) : track
}

function altGroups(tracks: MediaCatalogTrack[]): MediaCatalogTrack[][] {
  const groups = new Map<number | MediaCatalogTrack, MediaCatalogTrack[]>()
  for (const track of tracks) {
    if (track.packaging === 'cmaf') {
      continue
    }
    const key = track.altGroup ?? track
    groups.set(key, [...(groups.get(key) ?? []), track])
  }
  return [...groups.values()]
}

function shortestName(tracks: MediaCatalogTrack[]): MediaCatalogTrack {
  return tracks.reduce((shortest, track) => (track.name.length < shortest.name.length ? track : shortest))
}
