import { expect, test } from '@playwright/test'
import { type GatedFrame, SilenceGate } from './silenceGate'

const FRAME_MICROS = 20_000

/// Each frame's activity, as a run of `active` frames and one of quiet ones in turn.
function runs(...lengths: number[]): boolean[] {
  return lengths.flatMap((length, index) => Array.from({ length }, () => index % 2 === 0))
}

function sendAll(activity: boolean[]): { sent: GatedFrame<number>; at: number }[] {
  const gate = new SilenceGate<number>()
  return activity.flatMap((active, at) => gate.push(at, FRAME_MICROS, active).map((sent) => ({ sent, at })))
}

const label = ({ kind, frame }: GatedFrame<number>) => `${kind} ${frame}`

test('after 200 ms of quiet a silence goes out every 400 ms, and speech brings the frame before it', () => {
  // Arrange: five frames of speech, 50 quiet ones, and speech again
  const activity = runs(5, 50, 2)

  // Act
  const sent = sendAll(activity).map(({ sent }) => label(sent))

  // Assert
  const speechAndTail = Array.from({ length: 15 }, (_, i) => `audio ${i}`)
  expect(sent).toEqual([...speechAndTail, 'silence 15', 'silence 35', 'audio 54', 'audio 55', 'audio 56'])
})

test('a quiet frame past the 200 ms goes out as audio when speech follows it', () => {
  // Act / Assert
  expect(sendAll(runs(1, 11, 1)).map(({ sent }) => label(sent))).toEqual(
    Array.from({ length: 13 }, (_, i) => `audio ${i}`)
  )
})

test('whatever the microphone hears, all speech is sent in order and the silence is told in time', () => {
  // Arrange
  const random = seededRandom(0x5eed)
  for (let round = 0; round < 500; round += 1) {
    const lengths = Array.from({ length: 1 + Math.floor(random() * 12) }, () => {
      const edges = [0, 1, 2, 9, 10, 11, 12, 13, 30, 31, 32, 50, 51]
      return random() < 0.7 ? edges[Math.floor(random() * edges.length)] : Math.floor(random() * 200)
    })
    const activity = runs(...lengths)

    // Act
    const sent = sendAll(activity)

    // Assert
    const frames = sent.map(({ sent }) => sent.frame)
    const audio = new Set(sent.filter(({ sent }) => sent.kind === 'audio').map(({ sent }) => sent.frame))
    const silences = sent.filter(({ sent }) => sent.kind === 'silence').map(({ sent }) => sent.frame)
    expect({
      outOfOrder: frames.filter((frame, i) => i > 0 && frame <= frames[i - 1]),
      speechNotSent: activity.flatMap((active, i) => (active && !audio.has(i) ? [i] : [])),
      onsetsNotSent: activity.flatMap((active, i) => (active && i > 0 && !audio.has(i - 1) ? [i - 1] : [])),
      heldLonger: sent.filter(({ sent, at }) => at - sent.frame > 1),
      silencesNearSpeech: silences.filter((i) => activity.slice(Math.max(0, i - 10), i + 2).includes(true)),
      gapsOver400Ms: frames.filter((frame, i) => i > 0 && frame - frames[i - 1] > 20)
    }).toEqual({
      outOfOrder: [],
      speechNotSent: [],
      onsetsNotSent: [],
      heldLonger: [],
      silencesNearSpeech: [],
      gapsOver400Ms: []
    })
  }
})

function seededRandom(seed: number): () => number {
  let state = seed
  return () => {
    state = (Math.imul(state, 1664525) + 1013904223) >>> 0
    return state / 0x1_0000_0000
  }
}
