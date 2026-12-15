import { expect, test } from '@playwright/test'

type FakeAudio = {
  trackName: string
  close: () => Promise<void>
  setVolume: (volume: number, timeConstantSeconds?: number) => void
}

class FakePlayer {
  readonly live = new Map<string, number>()
  readonly peak = new Map<string, number>()
  readonly volumes = new Map<string, number>()
  playerVolume = 1

  async addAudioTrack(name: string, listener: { onFirstScheduled?: (dueMs: number) => void }): Promise<FakeAudio> {
    const count = (this.live.get(name) ?? 0) + 1
    this.live.set(name, count)
    this.peak.set(name, Math.max(this.peak.get(name) ?? 0, count))
    const audio: FakeAudio = {
      trackName: name,
      setVolume: (volume: number) => this.volumes.set(name, volume),
      close: async () => {
        if ((this.live.get(name) ?? 0) <= 0) {
          return
        }
        this.live.set(name, (this.live.get(name) ?? 0) - 1)
      }
    }
    queueMicrotask(() => listener.onFirstScheduled?.(performance.now()))
    return audio
  }

  setVolume(volume: number): void {
    this.playerVolume = volume
  }
}

const LANGUAGES = [
  { lang: 'ja', label: '日本語', track: { name: 'audio_ja' } },
  { lang: 'en', label: 'English', track: { name: 'audio_en' } },
  { lang: 'es', label: 'Español', track: { name: 'audio_es' } }
]

async function setup(): Promise<{
  player: import('./translationPlayer').TranslationPlayer
  fake: FakePlayer
  stop: () => Promise<void>
}> {
  const { TranslationPlayer } = await import('./translationPlayer')
  const fake = new FakePlayer()
  const player = new TranslationPlayer({} as HTMLElement, {
    onStateChange: () => {},
    onLog: () => {},
    onCaption: () => {}
  })
  player.languages = LANGUAGES as never
  ;(player as unknown as { view: unknown }).view = {
    player: {
      addAudioTrack: (name: string, listener: { onFirstScheduled?: (dueMs: number) => void }) =>
        fake.addAudioTrack(name, listener),
      setVolume: (volume: number) => fake.setVolume(volume)
    }
  }
  return { player, fake, stop: () => player.stop() }
}

function settle(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 10))
}

test('returning to the original and the translation again inside the close delay keeps one subscription', async () => {
  // Arrange
  const { player, fake, stop } = await setup()
  await player.selectLanguage('en')
  await settle()
  expect(fake.live.get('audio_en')).toBe(1)

  // Act
  await player.selectLanguage('ja')
  await player.selectLanguage('en')
  await settle()

  // Assert
  expect(player.language).toBe('en')
  expect(fake.peak.get('audio_en')).toBe(1)
  expect(fake.live.get('audio_en')).toBe(1)
  expect(fake.volumes.get('audio_en')).toBe(1)
  await stop()
})

test('switching to another translation and back inside the close delay keeps one subscription', async () => {
  // Arrange
  const { player, fake, stop } = await setup()
  await player.selectLanguage('en')
  await settle()
  await player.selectLanguage('es')
  await settle()
  expect(fake.live.get('audio_en')).toBe(1)
  expect(fake.live.get('audio_es')).toBe(1)

  // Act
  await player.selectLanguage('en')
  await settle()

  // Assert
  expect(player.language).toBe('en')
  expect(fake.peak.get('audio_en')).toBe(1)
  expect(fake.live.get('audio_en')).toBe(1)
  await stop()
})
