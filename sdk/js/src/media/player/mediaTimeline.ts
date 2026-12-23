import type { GroupMark } from './rewind'

const MICROS_PER_MILLI = 1_000
const MILLIS_PER_SECOND = 1_000
const SECONDS_PER_MINUTE = 60
const SECONDS_PER_HOUR = 3_600

type MediaTimelineRecord = {
  presentationTimeMs: number
  groupId: bigint
  timestampMs: number
}

/// draft-ietf-moq-msf-02 §7.1.1: `[presentation time ms, [group id, object id], wallclock ms]`,
/// the wallclock 0 for VOD.
type MediaTimelineEntry = [number, [number, number], number]

function parseMediaTimeline(document: string): MediaTimelineRecord[] {
  return (JSON.parse(document) as MediaTimelineEntry[]).map(([presentationTimeMs, [groupId], wallclockMs]) => {
    if (!Number.isFinite(presentationTimeMs) || !Number.isFinite(wallclockMs)) {
      throw new Error('a media timeline record has no presentation time or wallclock')
    }
    return {
      presentationTimeMs,
      groupId: BigInt(groupId),
      timestampMs: wallclockMs === 0 ? presentationTimeMs : wallclockMs
    }
  })
}

export class MediaTimeline {
  private records: MediaTimelineRecord[] = []

  replace(document: string): void {
    this.records = parseMediaTimeline(document).sort(
      (left, right) => left.presentationTimeMs - right.presentationTimeMs
    )
  }

  reset(): void {
    this.records = []
  }

  groupMarks(): GroupMark[] {
    return this.records.map(({ groupId, timestampMs }) => ({ groupId, captureMicros: timestampMs * MICROS_PER_MILLI }))
  }

  elapsedMsAt(captureMicros: number): number | undefined {
    const captureMs = captureMicros / MICROS_PER_MILLI
    const anchor = this.records.findLast((record) => record.timestampMs <= captureMs) ?? this.records[0]
    if (!anchor) {
      return undefined
    }
    return Math.max(0, anchor.presentationTimeMs + (captureMs - anchor.timestampMs))
  }
}

export function formatElapsed(millis: number): string {
  const totalSeconds = Math.floor(millis / MILLIS_PER_SECOND)
  const hours = Math.floor(totalSeconds / SECONDS_PER_HOUR)
  const minutes = Math.floor(totalSeconds / SECONDS_PER_MINUTE) % SECONDS_PER_MINUTE
  const seconds = totalSeconds % SECONDS_PER_MINUTE
  return hours > 0 ? `${hours}:${pad(minutes)}:${pad(seconds)}` : `${minutes}:${pad(seconds)}`
}

function pad(value: number): string {
  return String(value).padStart(2, '0')
}
