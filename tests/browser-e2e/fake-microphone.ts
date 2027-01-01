import type { Page } from '@playwright/test'

interface FakeMicrophone {
  destination: MediaStreamAudioDestinationNode
  noise: AudioBufferSourceNode
}

/// `smoothing` of 1 leaves the noise white.
export async function replaceMicrophoneWithNoise(page: Page, amplitude: number, smoothing = 1): Promise<void> {
  await page.evaluate(
    ({ amplitude, smoothing }) => {
      const target = window as unknown as { fakeMicrophones: FakeMicrophone[] }
      target.fakeMicrophones = []
      navigator.mediaDevices.getUserMedia = async () => {
        const context = new AudioContext({ sampleRate: 48_000 })
        const buffer = context.createBuffer(1, 48_000, 48_000)
        const samples = buffer.getChannelData(0)
        let sample = 0
        for (let i = 0; i < samples.length; i++) {
          sample += smoothing * ((Math.random() * 2 - 1) * amplitude - sample)
          samples[i] = sample
        }
        const noise = new AudioBufferSourceNode(context, { buffer, loop: true })
        const destination = context.createMediaStreamDestination()
        noise.connect(destination)
        noise.start()
        target.fakeMicrophones.push({ destination, noise })
        return destination.stream
      }
    },
    { amplitude, smoothing }
  )
}

/// Replaces the noise of the fake microphone, on the tracks the page already reads, with what
/// RNNoise takes for speech: five vowels in turn, each a pulse train at the pitch of a voice through
/// the vowel's three formants.
export async function speakIntoMicrophone(page: Page): Promise<void> {
  await page.evaluate(() => {
    const vowels = [
      [730, 1090, 2440],
      [270, 2290, 3010],
      [300, 870, 2240],
      [530, 1840, 2480],
      [570, 840, 2410]
    ]
    const bandwidths = [80, 90, 120]
    const rate = 48_000
    const vowelLength = 0.4 * rate
    const samples = new Float32Array(vowels.length * vowelLength)
    const delayed = bandwidths.map(() => [0, 0])
    let phase = 0
    for (let i = 0; i < samples.length; i++) {
      // The pitch wavers by 5 % once a second, as a voice's does.
      phase += (130 * (1 + 0.05 * Math.sin((2 * Math.PI * i) / rate))) / rate
      let sample = phase >= 1 ? 1 : 0
      phase %= 1
      vowels[Math.floor(i / vowelLength)].forEach((formant, k) => {
        const radius = Math.exp((-Math.PI * bandwidths[k]) / rate)
        const a1 = 2 * radius * Math.cos((2 * Math.PI * formant) / rate)
        const a2 = -radius * radius
        sample = (1 - a1 - a2) * sample + a1 * delayed[k][0] + a2 * delayed[k][1]
        delayed[k] = [sample, delayed[k][0]]
      })
      const position = (i % vowelLength) / vowelLength
      samples[i] = position < 0.8 ? sample * Math.sin((Math.PI * position) / 0.8) : 0
    }
    const rms = Math.sqrt(samples.reduce((sum, sample) => sum + sample * sample, 0) / samples.length)

    const { fakeMicrophones } = window as unknown as { fakeMicrophones: FakeMicrophone[] }
    for (const { destination, noise } of fakeMicrophones) {
      const context = noise.context
      const buffer = context.createBuffer(1, samples.length, rate)
      buffer.copyToChannel(
        samples.map((sample) => (sample * 0.1) / rms),
        0
      )
      noise.stop()
      const speech = new AudioBufferSourceNode(context, { buffer, loop: true })
      speech.connect(destination)
      speech.start()
    }
  })
}
