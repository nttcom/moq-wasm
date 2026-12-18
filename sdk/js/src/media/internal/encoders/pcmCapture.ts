import workletSource from './pcmCaptureWorklet.js?raw'

export type PcmBatch = {
  timestampMicros: number
  sampleRate: number
  numberOfChannels: number
  numberOfFrames: number
  data: Float32Array<ArrayBuffer>
}

export type PcmCapture = {
  port: MessagePort
  close: () => void
}

/// The audio of `track` as 10 ms PCM batches, for a page without
/// `MediaStreamTrackProcessor` (Safari), which reads audio only through Web
/// Audio, or for an encoder that needs a given `sampleRate`.
export async function capturePcm(track: MediaStreamTrack, sampleRate?: number): Promise<PcmCapture> {
  const context = new AudioContext(sampleRate === undefined ? undefined : { sampleRate })
  try {
    // A Blob URL, not an asset: a consumer's bundler would inline the small
    // module as a data URL, or not emit it at all.
    const workletUrl = URL.createObjectURL(new Blob([workletSource], { type: 'text/javascript' }))
    try {
      await context.audioWorklet.addModule(workletUrl)
    } finally {
      URL.revokeObjectURL(workletUrl)
    }
    const source = context.createMediaStreamSource(new MediaStream([track]))
    const node = new AudioWorkletNode(context, 'pcm-capture')
    const { port1, port2 } = new MessageChannel()
    node.port.postMessage(port1, [port1])
    source.connect(node)
    // Connect to the destination so the graph pulls the node; it writes no
    // output, so this plays silence.
    node.connect(context.destination)
    void context.resume()
    return {
      port: port2,
      close: () => {
        source.disconnect()
        void context.close()
      }
    }
  } catch (error) {
    void context.close()
    throw error
  }
}

export function pcmFrames(port: MessagePort): ReadableStream<AudioData> {
  return new ReadableStream({
    start(controller) {
      port.onmessage = ({ data }: MessageEvent<PcmBatch>) => {
        controller.enqueue(
          new AudioData({
            format: 'f32-planar',
            sampleRate: data.sampleRate,
            numberOfChannels: data.numberOfChannels,
            numberOfFrames: data.numberOfFrames,
            timestamp: data.timestampMicros,
            data: data.data
          })
        )
      }
    }
  })
}
