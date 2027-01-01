import type { MediaCatalogTrack } from '../../catalog'
import { parseAudioChannelCount } from '../audioChannelConfig'

export function audioDecoderConfig(
  track: Pick<MediaCatalogTrack, 'codec' | 'samplerate' | 'channelConfig' | 'initData'>
): AudioDecoderConfig {
  const codec = track.codec || 'opus'
  return {
    codec,
    sampleRate: track.samplerate ?? 48_000,
    numberOfChannels: parseAudioChannelCount(track.channelConfig) ?? 1,
    description: codec.startsWith('mp4a') && track.initData ? decodedInitData(track.initData) : undefined
  }
}

/// `undefined` for data that is not base64, so that selecting the track does
/// not throw.
function decodedInitData(initData: string): Uint8Array<ArrayBuffer> | undefined {
  try {
    return Uint8Array.from(atob(initData), (byte) => byte.charCodeAt(0))
  } catch {
    return undefined
  }
}
