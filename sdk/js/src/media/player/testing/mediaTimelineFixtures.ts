import type { CatalogMediaTimeline, MediaCatalogTrack, NamedTrack } from '../../catalog'
import { SeekTimeline } from '../seekTimeline'

export const GROUP_MS = 2_000
export const FIRST_ENCODED_AT_MS = 1_759_924_100_000

export function groupStartMicros(first: number, groupId: number): number {
  return (FIRST_ENCODED_AT_MS + (groupId - first) * GROUP_MS) * 1_000
}

export function roomTrack(name: string): NamedTrack {
  return { name, namespace: 'room' }
}

export function timeline(name: string, depends: string[]): MediaCatalogTrack {
  return { name, label: name, packaging: 'mediatimeline', depends }
}

/// `timeline`, as a catalog lists it with the tracks it covers in `namespace`.
export function listedTimeline(name: string, depends: string[], namespace = 'room'): CatalogMediaTimeline {
  return { track: timeline(name, depends), namespace, covers: depends.map((covered) => ({ name: covered, namespace })) }
}

/// A media timeline listing groups at the wall-clock capture times `captureMs`
/// of `[groupId, captureMs]` entries in ascending capture order.
export function timelineAt(entries: [groupId: number, captureMs: number][]): string {
  const records = entries.map(([groupId, captureMs], index) => [index * GROUP_MS, [groupId, 0], captureMs])
  return JSON.stringify(records)
}

export function timelineObject(first: number, last: number): string {
  const records = []
  for (let groupId = first; groupId <= last; groupId += 1) {
    const presentationMs = (groupId - first) * GROUP_MS
    records.push([presentationMs, [groupId, 0], FIRST_ENCODED_AT_MS + presentationMs])
  }
  return JSON.stringify(records)
}

export function followingVideoTimeline(): SeekTimeline {
  const seek = new SeekTimeline()
  seek.followMediaTimeline(listedTimeline('video_timeline', ['video', 'audio']))
  return seek
}

export function vodTracks(trackDuration: number | undefined): MediaCatalogTrack[] {
  return ['video', 'audio'].map((name) => ({ name, label: name, isLive: false, trackDuration }))
}
