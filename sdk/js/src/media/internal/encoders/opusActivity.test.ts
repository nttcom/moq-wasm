import { expect, test } from '@playwright/test'
import { OpusActivity } from './opusActivity'
import { SilenceGate } from './silenceGate'

// The signal and what libopus 1.6.1 makes of it are from moq-dev/moq#9031
// (MIT, `sdk/js/third-party/opus-activity.txt`).

/// Five seconds: a voiced talker, room tone, a fan switched on at 2 s (about
/// -50 dBov, 20 dB over the room), and the talker back over the fan at 4 s.
function signal(rate: number): Float32Array {
  let state = 3
  const random = () => {
    state = (Math.imul(state, 1103515245) + 12345) | 0
    return (state >>> 8) / 0x1000000 - 0.5
  }
  // A one-pole low-pass, for the fan's rumble.
  let fan = 0
  let phase = 0
  return Float32Array.from({ length: rate * 5 }, (_, n) => {
    const t = n / rate
    const room = random() * 0.001
    fan += 0.05 * (random() - fan)
    const rumble = t >= 2 ? fan * 0.07 : 0
    // A voiced talker: harmonics of a gliding pitch, in syllables.
    phase += (2 * Math.PI * (130 + 25 * Math.sin(2 * Math.PI * 1.7 * t))) / rate
    const syllable = Math.max(0, Math.sin(2 * Math.PI * 2.5 * t)) ** 2
    let voice = 0
    for (let h = 1; h <= 20; h++) voice += Math.sin(h * phase) / h
    const talking = t < 1 || t >= 4
    return Math.round((room + rumble + (talking ? 0.1 * syllable * voice : 0)) * 32767) / 32768
  })
}

/// libopus's activity probability of each 20 ms frame at 48 kHz.
// prettier-ignore
const LIBOPUS_48K_20MS = [
  0.8182,0.3327,0.288,0.4999,0.1943,0.7671,0.9826,0.9957,0.9971,0.9937,0.9935,0.9901,0.9951,0.9981,0.9965,0.9906,0.9645,0.7813,0.4051,0.1588,0.71,0.9784,0.9974,0.9988,0.9993,
  0.9995,0.9995,0.9993,0.9996,0.9996,0.9991,0.9989,0.9994,0.9996,0.9989,0.9971,0.9916,0.9385,0.7438,0.3797,0.8674,0.9914,0.9984,0.9995,0.9995,0.9994,0.9997,0.9998,0.9998,0.9997,
  0.9995,0.9992,0.9996,0.9997,0.9988,0.997,0.9913,0.9349,0.736,0.4328,0.2175,0.1082,0.0689,0.0437,0.0316,0.0248,0.0218,0.0171,0.0148,0.013,0.0105,0.0086,0.0072,0.007,0.0058,
  0.0056,0.0049,0.0043,0.005,0.0049,0.0041,0.0033,0.0037,0.0035,0.0031,0.0038,0.0044,0.0036,0.0029,0.003,0.0042,0.0037,0.004,0.0032,0.0028,0.0025,0.0034,0.0034,0.0029,0.0029,
  0.8845,0.6886,0.5834,0.5155,0.6778,0.6534,0.7864,0.6319,0.5381,0.4244,0.3718,0.2828,0.2486,0.1984,0.1297,0.109,0.1073,0.1165,0.1195,0.1062,0.0734,0.0695,0.0442,0.035,0.0298,
  0.0281,0.0433,0.039,0.0263,0.02,0.0178,0.0301,0.0328,0.018,0.0309,0.0278,0.0285,0.0171,0.0291,0.0256,0.0166,0.0135,0.0132,0.0139,0.0117,0.0146,0.0106,0.0162,0.0144,0.0107,
  0.0084,0.0141,0.0341,0.0317,0.0186,0.0116,0.0097,0.0093,0.0075,0.0087,0.0124,0.0125,0.0161,0.0114,0.0083,0.0133,0.0133,0.0119,0.0081,0.0111,0.0071,0.0068,0.0104,0.0173,0.0169,
  0.0127,0.0101,0.0099,0.0089,0.0092,0.0091,0.0101,0.0099,0.0072,0.0079,0.0145,0.0128,0.0105,0.011,0.0078,0.0071,0.0145,0.0103,0.0136,0.0132,0.015,0.0074,0.0055,0.0049,0.0045,
  0.0176,0.8409,0.9774,0.99,0.9882,0.9855,0.9788,0.9904,0.9926,0.9844,0.9826,0.986,0.9939,0.9931,0.9887,0.984,0.9556,0.8364,0.7268,0.5763,0.3204,0.9375,0.9947,0.9988,0.999,
  0.9991,0.9993,0.9997,0.9998,0.9997,0.9994,0.9993,0.9996,0.9992,0.9966,0.9915,0.9478,0.7909,0.4993,0.2601,0.1447,0.8749,0.9944,0.9986,0.9984,0.9987,0.9986,0.9993,0.9989,0.9983,
]

/// The 20 ms frames its encoder sent no audio for (VoIP, 32 kbps, complexity 9).
const LIBOPUS_48K_DTX =
  '0000000000000000000000000000000000000000000000000000000000000000000000001111111111111111111111111111000000000000000000000000000000111111111111111111111111111111111111111111111111111111111111111111111100000000000000000000000000000000000000000000000000'

function frames(samples: Float32Array, sampleRate: number): Float32Array[] {
  const length = sampleRate / 50
  return Array.from({ length: samples.length / length }, (_, i) => samples.subarray(i * length, (i + 1) * length))
}

function sentFrames(samples: Float32Array, sampleRate: number): number[] {
  const activity = new OpusActivity(sampleRate)
  const gate = new SilenceGate<number>()
  return frames(samples, sampleRate).flatMap((frame, index) =>
    gate
      .push(index, 20_000, activity.isActive([frame]))
      .filter(({ kind }) => kind === 'audio')
      .map(({ frame: sent }) => sent)
  )
}

for (const channelCount of [1, 2]) {
  test(`a frame of ${channelCount} channels is scored as libopus scores it`, () => {
    // Arrange
    const activity = new OpusActivity(48_000)

    // Act
    const probabilities = frames(signal(48_000), 48_000).map((frame) =>
      activity.probability(Array.from({ length: channelCount }, () => frame))
    )

    // Assert: the port runs in double precision where libopus runs in float
    expect(probabilities).toHaveLength(LIBOPUS_48K_20MS.length)
    probabilities.forEach((probability, i) => {
      expect(Math.abs(probability! - LIBOPUS_48K_20MS[i])).toBeLessThan(1e-4)
    })
  })
}

test('the frames libopus sends are sent, and the frame before each return of the sound', () => {
  // Arrange
  const expected = [...LIBOPUS_48K_DTX].flatMap((dtx, i, all) => (dtx === '0' || all[i + 1] === '0' ? [i] : []))

  // Act / Assert
  expect(sentFrames(signal(48_000), 48_000)).toEqual(expected)
})

for (const sampleRate of [16_000, 24_000, 44_100, 48_000]) {
  test(`at ${sampleRate} Hz the talker is sent whole and the room and the fan are not`, () => {
    // Act
    const sent = new Set(sentFrames(signal(sampleRate), sampleRate))

    // Assert: the talker's first and last second, and nothing of the settled room and fan, whose last
    // frame may lead into what follows
    const talking = Array.from({ length: 48 }, (_, i) => [i, 200 + i]).flat()
    expect(talking.filter((i) => !sent.has(i))).toEqual([])
    const settled = Array.from({ length: 200 }, (_, i) => i).filter((i) => (i >= 75 && i < 99) || (i >= 145 && i < 199))
    expect(settled.filter((i) => sent.has(i))).toEqual([])
  })
}

test('the room of somebody who has not spoken yet is not sent', () => {
  // Arrange: room tone alone, about -81 dBov
  const room = signal(48_000)
    .subarray(48_000, 96_000)
    .map((sample) => sample / 2)

  // Act
  const sent = sentFrames(room, 48_000)

  // Assert: what the analysis takes to settle, and 200 ms
  expect(sent.length).toBeLessThan(25)
})

test("a quiet talker's hiss is sent before a louder sound was heard", () => {
  // Arrange: noise of -65 dBov, which alone does not score as speech
  const room = signal(48_000).subarray(48_000, 96_000)
  const hiss = room.map((sample) => sample * 10 ** (10 / 20))

  // Act / Assert
  expect(sentFrames(hiss, 48_000)).toEqual(Array.from({ length: 50 }, (_, i) => i))
})

test('digital silence is inactive', () => {
  // Act / Assert
  expect(new OpusActivity(48_000).isActive([new Float32Array(960)])).toBe(false)
})
