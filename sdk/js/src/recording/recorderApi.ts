import { type RecordingToken, bearerHeaders } from './http'
import { RecorderError } from './recording'

export type RecordingLayout = 'combined' | 'per-track'
export type RecordingFormat = 'mp4' | 'moq'

export type RoomRecordingState = 'starting' | 'recording' | 'stopping' | 'finished' | 'failed'

export type JobState = 'waiting' | 'running' | 'done' | 'skipped' | 'failed'

export interface RoomRecording {
  id: string
  namespace_prefix: string
  layout: RecordingLayout
  format: RecordingFormat
  state: RoomRecordingState
  error: string | null
  members: { namespace: string; started_at_ms: number; finished: boolean; error: string | null }[]
  /// `null` unless the recording was started with `composite`.
  composite: { state: JobState; error: string | null } | null
  /// `null` unless the recording was transcribed.
  transcript: { state: JobState; error: string | null } | null
}

/// A recorder and the bearer token its requests carry, read on every request so a refreshed one is used.
export interface Recorder {
  url: string
  token: RecordingToken
}

/// The recorder's recordings under `namespacePrefix`. Rejects with
/// `RecorderError` when the recorder refuses the request or answers without a
/// recordings list.
export async function listRecordings(recorder: Recorder, namespacePrefix: string): Promise<RoomRecording[]> {
  const query = new URLSearchParams({ namespace_prefix: namespacePrefix })
  const response = await fetch(`${recorder.url}/recordings?${query}`, {
    headers: await bearerHeaders(recorder.token)
  })
  const body: { recordings?: RoomRecording[]; error?: unknown } | null = await response.json().catch(() => ({}))
  if (!response.ok) {
    throw new RecorderError(
      response.status,
      typeof body?.error === 'string' ? body.error : `recorder answered ${response.status}`
    )
  }
  const recordings = body?.recordings
  if (!Array.isArray(recordings)) {
    throw new RecorderError(response.status, 'recorder answered without a recordings list')
  }
  return recordings
}
