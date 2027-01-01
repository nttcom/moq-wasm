import { expect, test } from '@playwright/test'
import { parseAudioChannelCount } from './audioChannelConfig'

test('a channel config is a name, a count, or a count with ch', () => {
  for (const [channelConfig, channels] of [
    ['mono', 1],
    ['stereo', 2],
    ['2', 2],
    ['6ch', 6],
    ['0', undefined],
    ['5.1', undefined],
    [undefined, undefined]
  ] as const) {
    // Act / Assert
    expect(parseAudioChannelCount(channelConfig), `${channelConfig}`).toBe(channels)
  }
})
