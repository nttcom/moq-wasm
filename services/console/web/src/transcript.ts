import type { TranscriptSegment } from './api'

function pad(value: number, width: number): string {
  return String(value).padStart(width, '0')
}

export function formatClock(ms: number): string {
  const totalSeconds = Math.max(0, Math.floor(ms / 1000))
  return `${pad(Math.floor(totalSeconds / 60), 2)}:${pad(totalSeconds % 60, 2)}`
}

export function formatVttTimestamp(ms: number): string {
  const value = Math.max(0, Math.floor(ms))
  const hours = Math.floor(value / 3_600_000)
  const minutes = Math.floor((value % 3_600_000) / 60_000)
  const seconds = Math.floor((value % 60_000) / 1000)
  return `${pad(hours, 2)}:${pad(minutes, 2)}:${pad(seconds, 2)}.${pad(value % 1000, 3)}`
}

export function speakerName(speaker: string, room: string): string {
  if (speaker.startsWith(`${room}/`)) {
    return speaker.slice(room.length + 1)
  }
  return speaker
}

export function formatTranscriptText(segments: TranscriptSegment[], room: string): string {
  if (segments.length === 0) {
    return ''
  }
  const lines = segments.map(
    (segment) => `[${formatClock(segment.start_ms)}] ${speakerName(segment.speaker, room)}: ${segment.text}`
  )
  return `${lines.join('\n')}\n`
}

function escapeVtt(value: string): string {
  return value.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')
}

export function formatTranscriptVtt(segments: TranscriptSegment[], room: string): string {
  if (segments.length === 0) {
    return 'WEBVTT\n'
  }
  const cues = segments.map((segment) => {
    const timing = `${formatVttTimestamp(segment.start_ms)} --> ${formatVttTimestamp(segment.end_ms)}`
    return `${timing}\n<v ${escapeVtt(speakerName(segment.speaker, room))}>${escapeVtt(segment.text)}`
  })
  return `WEBVTT\n\n${cues.join('\n\n')}\n`
}
