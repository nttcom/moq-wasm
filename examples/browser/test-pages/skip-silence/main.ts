import { MoqSession } from 'moq-wasm'
import { RemoteBroadcast, type SourceOptions, type SourceView, createBroadcast } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import { connectOptions } from '../../utils/access'

export type Variant = { namespace: string[]; options: Pick<SourceOptions, 'skipSilence' | 'audioDelivery'> }
/// Unix times in ms.
export type Turn = { startMs: number; endMs: number }

const SOURCE_NAME = 'microphone'
const VOICE_GAIN = 0.2
/// About -74 dBov, a quiet room.
const ROOM_NOISE_GAIN = 0.0002
const HEARD_LEVEL = 0.02
const HEARD_WINDOW = 256
const HEARD_POLL_MS = 4
/// The window is shorter than a period of the voice, so its fading end crosses the level more than once.
const QUIET_AFTER_MS = 50

/// One microphone for every variant: a voice that speaks for `spokenMs` out of
/// every `periodMs`, over the noise of a room.
async function publish(
  url: string,
  variants: Variant[],
  { turns, spokenMs, periodMs }: { turns: number; spokenMs: number; periodMs: number }
): Promise<void> {
  const context = new AudioContext({ sampleRate: 48_000 })
  const microphone = context.createMediaStreamDestination()
  const voice = context.createGain()
  voice.gain.value = 0
  for (const [harmonic, gain] of [1, 0.6, 0.4, 0.3].entries()) {
    const oscillator = new OscillatorNode(context, { frequency: 150 * (harmonic + 1) })
    oscillator.connect(new GainNode(context, { gain: gain * VOICE_GAIN })).connect(voice)
    oscillator.start()
  }
  voice.connect(microphone)
  const noise = context.createBuffer(1, context.sampleRate, context.sampleRate)
  noise.getChannelData(0).forEach((_, index, samples) => (samples[index] = (Math.random() * 2 - 1) * ROOM_NOISE_GAIN))
  const room = new AudioBufferSourceNode(context, { buffer: noise, loop: true })
  room.connect(microphone)
  room.start()

  const session = await MoqSession.connect(url, connectOptions())
  for (const { namespace, options } of variants) {
    const broadcast = await createBroadcast(session, namespace)
    const [track] = microphone.stream.clone().getAudioTracks()
    await broadcast.addSource(SOURCE_NAME, { audio: track, ...options })
  }
  const first = context.currentTime + 3
  for (let turn = 0; turn < turns; turn += 1) {
    const start = first + (turn * periodMs) / 1_000
    voice.gain.setValueAtTime(1, start)
    voice.gain.setValueAtTime(0, start + spokenMs / 1_000)
  }
}

let analyser: AnalyserNode | undefined
const heard: Turn[] = []
const received: { atMs: number; bytes: number }[] = []
let view: SourceView | undefined

const nowMs = () => performance.timeOrigin + performance.now()

/// Listens to what the player gives the speakers.
function tapSpeakers(): void {
  const connect = AudioNode.prototype.connect as (this: AudioNode, ...args: unknown[]) => unknown
  AudioNode.prototype.connect = function (this: AudioNode, ...args: unknown[]) {
    if (args[0] instanceof AudioDestinationNode) {
      analyser ??= new AnalyserNode(this.context, { fftSize: HEARD_WINDOW })
      connect.call(this, analyser)
    }
    return connect.apply(this, args)
  } as typeof AudioNode.prototype.connect
  const samples = new Float32Array(HEARD_WINDOW)
  let lastLoudMs = -Infinity
  setInterval(() => {
    analyser?.getFloatTimeDomainData(samples)
    const atMs = nowMs()
    if (samples.some((sample) => Math.abs(sample) > HEARD_LEVEL)) {
      if (heard.at(-1)?.endMs !== Infinity) {
        heard.push({ startMs: atMs, endMs: Infinity })
      }
      lastLoudMs = atMs
    } else if (heard.at(-1)?.endMs === Infinity && atMs - lastLoudMs > QUIET_AFTER_MS) {
      heard[heard.length - 1].endMs = lastLoudMs
    }
  }, HEARD_POLL_MS)
}

async function listen(url: string, namespace: string[]): Promise<void> {
  tapSpeakers()
  const session = await MoqSession.connect(url, connectOptions())
  const remote = new RemoteBroadcast(session, namespace)
  remote.listen({
    onSourceAdd: (added) => {
      view = added
      document.getElementById('player')?.append(added.element)
    }
  })
  // A session takes a track once, and the player's has it.
  const counting = await MoqSession.connect(url, connectOptions())
  const subscription = await counting.subscribe(namespace, `${SOURCE_NAME}_audio`)
  void (async () => {
    for await (const { objectPayload } of subscription) {
      received.push({ atMs: nowMs(), bytes: objectPayload.length })
    }
  })()
}

function snapshot() {
  const stats = view?.stats()
  return {
    heard: [...heard],
    received: [...received],
    audioBreaks: stats?.audioBreaks,
    audioConcealedMs: stats?.audioConcealedMs,
    maxAudioArrivalGapMs: stats?.maxArrivalGapMs.audio,
    syncOffsetMs: stats?.syncOffsetMs,
    bufferMs: stats?.bufferMs,
    targetBufferMs: stats?.targetBufferMs
  }
}

const api = { publish, listen, snapshot }

declare global {
  interface Window {
    skipSilenceE2E: typeof api
  }
}

window.skipSilenceE2E = api
