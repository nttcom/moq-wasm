import type { WorkerLogMessage } from '../../../core/log'
import type { AudioCatalogMessage, SubgroupWorkerMessage } from '../jitterBufferTypes'
import type { DredRecovery } from './dredPlayout'

/// `receivedAtUnixMs` is Unix time, because the page and this worker have
/// different `performance.now()` origins.
export type FrameIds = { groupId: bigint; objectId: bigint; receivedAtUnixMs: number }

export type VideoDecoderInput =
  | SubgroupWorkerMessage
  | { type: 'config'; holdMs: number; releaseMarginMs: number }
  | { type: 'catalog'; codec?: string; descriptionBase64?: string }
  | { type: 'timeline'; captureMicros?: number; dueAtUnixMs?: number }

/// How far the video decoder is behind, and the chunks waiting in its queue.
export type DecodeLag = { lagMs: number; queued: number }

export type VideoDecoderOutput =
  | ({ type: 'frame'; frame: VideoFrame } & FrameIds)
  | { type: 'keyFrameNeeded'; groupId: bigint }
  | { type: 'backlogDropped'; frames: number }
  | ({ type: 'decodeLag' } & DecodeLag)
  | WorkerLogMessage

export type AudioDecoderInput =
  SubgroupWorkerMessage | AudioCatalogMessage | { type: 'timeline'; captureMicros?: number; handOverAtUnixMs?: number }

export type AudioDecoderOutput =
  | {
      type: 'audioData'
      audioData: AudioData
      captureTimestampMicros: number | undefined
      silent: boolean
      recovery: DredRecovery | undefined
    }
  | WorkerLogMessage
