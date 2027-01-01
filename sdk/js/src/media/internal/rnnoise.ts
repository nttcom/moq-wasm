import workletSource from './noiseSuppressorWorklet.js?raw'
import type { ProcessedAudio } from '../audioProcessor'
import { addWorkletModule, fetchBytes, loadOnce } from './assets'

const SAMPLE_RATE = 48_000

const fetchWasm = /* @__PURE__ */ loadOnce(() =>
  fetchBytes(new URL('../../../pkg/noise_suppressor.wasm', import.meta.url))
)

export async function suppressNoise(track: MediaStreamTrack): Promise<ProcessedAudio> {
  const context = new AudioContext({ sampleRate: SAMPLE_RATE })
  try {
    const wasmBytes = await fetchWasm()
    await addWorkletModule(context, workletSource)
    const source = context.createMediaStreamSource(new MediaStream([track]))
    const node = new AudioWorkletNode(context, 'noise-suppressor', {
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
