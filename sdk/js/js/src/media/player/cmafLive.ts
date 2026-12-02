import { MseSink, type MseSources, type MseTrackSource } from '../internal/mseSink'
import type { MediaKind } from './trackContext'
import type { ReceivedObject } from '../../core/session'
import type { MediaCatalogTrack } from '../catalog'

export function cmafSource(track: MediaCatalogTrack): MseTrackSource | undefined {
  if (!track.initData || !track.codec) {
    return undefined
  }
  const container = track.role === 'audio' ? 'audio/mp4' : 'video/mp4'
  return { mimeType: `${container}; codecs="${track.codec}"`, initSegment: Uint8Array.fromBase64(track.initData) }
}

export class CmafLive {
  sink: MseSink | undefined
  private awaitingKeyframe = true

  async open(element: HTMLVideoElement, sources: MseSources): Promise<MseSink | undefined> {
    const previous = this.sink
    this.sink = await MseSink.open(element, sources)
    this.awaitingKeyframe = true
    return previous
  }

  detach(): MseSink | undefined {
    const previous = this.sink
    this.sink = undefined
    return previous
  }

  close(): void {
    this.sink?.close()
    this.sink = undefined
    this.awaitingKeyframe = true
  }

  append(kind: MediaKind, object: ReceivedObject): void {
    if (!this.sink) {
      return
    }
    if (kind === 'video' && this.awaitingKeyframe) {
      if (object.objectId !== 0n) {
        return
      }
      this.awaitingKeyframe = false
    }
    const payload = new Uint8Array(object.objectPayload)
    if (kind === 'video') {
      this.sink.appendVideo(payload)
    } else {
      this.sink.appendAudio(payload)
    }
  }
}
