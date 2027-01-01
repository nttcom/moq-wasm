import { expect, test } from '@playwright/test'
import { audioDecoderConfig } from './audioDecoderConfig'

test('a track with every audio field is decoded as listed', () => {
  // Arrange
  const track = { codec: 'opus', samplerate: 24_000, channelConfig: '2ch', initData: 'EhA=' }

  // Act
  const config = audioDecoderConfig(track)

  // Assert: init data is a description only for AAC
  expect(config).toEqual({ codec: 'opus', sampleRate: 24_000, numberOfChannels: 2 })
})

test('a track without audio fields is decoded as 48 kHz mono Opus', () => {
  // Arrange
  const track = {}

  // Act
  const config = audioDecoderConfig(track)

  // Assert
  expect(config).toEqual({ codec: 'opus', sampleRate: 48_000, numberOfChannels: 1 })
})

test('the init data of an mp4a track is its description', () => {
  // Arrange
  const track = { codec: 'mp4a.40.2', initData: 'EhA=' }

  // Act
  const config = audioDecoderConfig(track)

  // Assert
  expect(config.description).toEqual(Uint8Array.of(0x12, 0x10))
})

test('init data that is not base64 leaves an mp4a track without a description', () => {
  // Arrange
  const track = { codec: 'mp4a.40.2', initData: '!' }

  // Act
  const config = audioDecoderConfig(track)

  // Assert
  expect(config.description).toBeUndefined()
})
