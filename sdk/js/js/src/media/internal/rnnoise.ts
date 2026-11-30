import workletSource from './noiseSuppressorWorklet.js?raw'
import type { ProcessedAudio } from '../audioProcessor'

/// RNNoise takes 48 kHz audio.
const SAMPLE_RATE = 48_000

let wasm: Promise<ArrayBuffer> | undefined

/// `track` through RNNoise (crates/noise-suppressor), as a new track.
export async function suppressNoise(track: MediaStreamTrack): Promise<ProcessedAudio> {
  const context = new AudioContext({ sampleRate: SAMPLE_RATE })
  try {
    const wasmBytes = await fetchWasm()
    // A Blob URL, not an asset: a consumer's bundler would inline the small
    // module as a data URL, or not emit it at all.
    const workletUrl = URL.createObjectURL(new Blob([workletSource], { type: 'text/javascript' }))
    try {
      await context.audioWorklet.addModule(workletUrl)
    } finally {
      URL.revokeObjectURL(workletUrl)
    }
    const source = context.createMediaStreamSource(new MediaStream([track]))
    const node = new AudioWorkletNode(context, 'noise-suppressor', {
      // One output channel per input channel, as the microphone has.
      outputChannelCount: [track.getSettings().channelCount ?? 1],
      // Bytes, not a `WebAssembly.Module`, which not every browser clones into a worklet.
      processorOptions: { wasm: wasmBytes }
    })
    const destination = context.createMediaStreamDestination()
    source.connect(node).connect(destination)
    void context.resume()
    const [output] = destination.stream.getAudioTracks()
    return {
      track: output,
      close: () => {
        source.disconnect()
        output.stop()
        void context.close()
      }
    }
  } catch (error) {
    void context.close()
    throw error
  }
}

/// Fetches the wasm once; a failed fetch is tried again at the next call.
function fetchWasm(): Promise<ArrayBuffer> {
  wasm ??= (async () => {
    const response = await fetch(new URL('../../../pkg/noise_suppressor.wasm', import.meta.url))
    if (!response.ok) {
      throw new Error(`noise_suppressor.wasm: HTTP ${response.status}`)
    }
    return response.arrayBuffer()
  })().catch((error: unknown) => {
    wasm = undefined
    throw error
  })
  return wasm
}
