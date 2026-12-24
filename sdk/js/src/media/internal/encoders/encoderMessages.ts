import type { WorkerLogMessage } from '../../../core/log'
import type { AudioLevel } from '../loc'
import type { AudioInput } from './publishStats'
import type { RenditionEncoderConfig } from './videoEncoderConfig'

export type ChunkMessage<Chunk, Metadata> = {
  type: 'chunk'
  chunk: Chunk
  metadata: Metadata | undefined
  captureTimestampMicros: number | undefined
}

export type VideoEncoderInput =
  | { type: 'keyframeInterval'; keyframeIntervalMicros: number }
  | { type: 'forceKeyframe' }
  | { type: 'wanted'; rendition: number; wanted: boolean }
  | { type: 'resendStillFrames' }
  | { type: 'encoderConfig'; config: Partial<VideoEncoderConfig> }
  | { type: 'renditionConfigs'; configs: RenditionEncoderConfig[] }
  | { type: 'videoStream'; videoStream: ReadableStream<VideoFrame> }
  | { type: 'videoTrack'; track: MediaStreamTrack }
  | { type: 'stop' }

export type VideoEncoderOutput =
  | (ChunkMessage<EncodedVideoChunk, EncodedVideoChunkMetadata> & { rendition: number })
  | {
      type: 'configError'
      reason: 'unsupported' | 'reconfigure_failed'
      message: string
      config: VideoEncoderConfig
      rendition: number
    }
  | { type: 'encoderError'; message: string; rendition: number }
  | { type: 'frameDropped' }
  | WorkerLogMessage

export type AudioPortInput = { audioPort: MessagePort; skipSilence: boolean }

export type AudioEncoderInput = { audioStream: ReadableStream<AudioData>; skipSilence: boolean } | AudioPortInput

export type AudioEncoderOutput =
  | (ChunkMessage<EncodedAudioChunk, EncodedAudioChunkMetadata> & { audioLevel: AudioLevel | undefined })
  | { type: 'input'; input: AudioInput }
  | { type: 'configError' }
  | { type: 'encoderError' }
  | WorkerLogMessage
