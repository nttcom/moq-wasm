import { expect, test } from '@playwright/test'

function memoryStorage(initial: Record<string, string> = {}) {
  const values = new Map(Object.entries(initial))
  return {
    getItem: (key: string) => values.get(key) ?? null,
    setItem: (key: string, value: string) => {
      values.set(key, value)
    },
    removeItem: (key: string) => {
      values.delete(key)
    }
  }
}

function installFakePage(): void {
  const expiresAt = Math.floor(Date.now() / 1000) + 3600
  const payload = btoa(JSON.stringify({ appId: 'temp-app', exp: expiresAt }))
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/, '')
  const token = `e30.${payload}.sig`
  const globals: Record<string, unknown> = {
    window: {
      location: { search: '', hash: '', href: 'https://localhost/', hostname: 'localhost' },
      history: { state: null, replaceState() {} },
      setTimeout: () => 0
    },
    document: { documentElement: { lang: 'en', dataset: {} } },
    localStorage: memoryStorage({
      'moqt.accessMode': 'temporary',
      'moqt.temporaryToken': JSON.stringify({ token, appId: 'temp-app', expiresAt })
    }),
    sessionStorage: memoryStorage()
  }
  for (const [name, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true })
  }
}

async function roomBots() {
  installFakePage()
  return import('./roomBots')
}

test('latestBot returns a bot in every state', async () => {
  // Arrange
  const { latestBot } = await roomBots()
  const states = ['starting', 'running', 'stopping', 'finished', 'failed']
  const answers = states.map((state) => ({ id: 'b1', state, bot_type: 'recorder' }))
  globalThis.fetch = async () => Response.json(answers.shift())

  // Act
  const bots = []
  for (const _ of states) {
    bots.push(await latestBot('recorder', 'app/room'))
  }

  // Assert
  expect(bots).toEqual(states.map((state) => ({ id: 'b1', state })))
})

for (const body of [null, [], {}, { id: 'b1' }, { id: '', state: 'running' }, { id: 'b1', state: 'unknown' }]) {
  test(`latestBot rejects the invalid bot answer ${JSON.stringify(body)}`, async () => {
    // Arrange
    const { latestBot } = await roomBots()
    globalThis.fetch = async () => Response.json(body)

    // Act / Assert
    await expect(latestBot('recorder', 'app/room')).rejects.toThrow(
      'bot-dispatcher answered an invalid bot for recorder'
    )
  })
}

test('startBot rejects an invalid bot answer', async () => {
  // Arrange
  const { startBot } = await roomBots()
  globalThis.fetch = async () => Response.json(null)

  // Act / Assert
  await expect(startBot('recorder', 'app/room', {})).rejects.toThrow(
    'bot-dispatcher answered an invalid bot for recorder'
  )
})

test('a failed bot answer of JSON null reports its status instead of throwing a TypeError', async () => {
  // Arrange
  const { startBot } = await roomBots()
  globalThis.fetch = async () => new Response('null', { status: 409 })

  // Act
  const request = startBot('recorder', 'app/room', {})

  // Assert
  await expect(request).rejects.toMatchObject({ message: 'bot-dispatcher answered 409', status: 409 })
})
