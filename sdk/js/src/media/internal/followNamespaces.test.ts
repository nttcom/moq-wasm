import { expect, test } from '@playwright/test'
import { followNamespaces } from './followNamespaces'
import type { LogRecord } from '../../core/init'
import { setSdkLogSink } from '../../core/log'
import { type MoqNamespaceWatch, type NamespaceEvent, SessionClosedError } from '../../core/session'
import { noteOwnBroadcast } from '../ownBroadcasts'
import { FakeTextTrackSession } from '../player/testing/fakeTextTrackSession'
import { settle } from '../../testing/settle'
import { collectReportedErrors } from './testing/reportedErrors'

const ROOM = ['app', 'room']
const TRANSCRIBER = ['app', 'room', 'bots', 'transcriber']
const BOB = ['app', 'room', 'bob']
const ALICE = ['app', 'room', 'alice']

type FakeBroadcast = { namespace: string[]; disposed: boolean; dispose(): Promise<void> }

type Behaviour = {
  filter?: (namespace: string[]) => boolean
  play?: (namespace: string[]) => void
  onBotChange?: (botType: string) => void
  onAdd?: (namespace: string[]) => void
  onRemove?: (namespace: string[]) => void
  dispose?: (namespace: string[]) => Promise<void>
}

const reported = collectReportedErrors()

type Following = {
  heard: string[]
  broadcasts: FakeBroadcast[]
  played: Map<string, FakeBroadcast>
  close(): Promise<void>
  followed: Promise<void>
}

async function following(
  fake: FakeTextTrackSession,
  behaviour: Behaviour = {},
  given?: MoqNamespaceWatch
): Promise<Following> {
  const heard: string[] = []
  const broadcasts: FakeBroadcast[] = []
  const played = new Map<string, FakeBroadcast>()
  let closed = false
  const watch = given ?? (await fake.session.watchNamespaces(ROOM))
  const followed = followNamespaces(
    fake.session,
    ROOM,
    watch,
    played,
    {
      filter: (namespace) => {
        heard.push(`filter ${namespace.join('/')}`)
        return behaviour.filter?.(namespace) ?? true
      },
      onBotChange: (botType, present) => {
        heard.push(`bot ${botType} ${present}`)
        behaviour.onBotChange?.(botType)
      },
      play: (namespace) => {
        behaviour.play?.(namespace)
        const broadcast = {
          namespace,
          disposed: false,
          async dispose() {
            this.disposed = true
            await behaviour.dispose?.(namespace)
          }
        }
        broadcasts.push(broadcast)
        return broadcast
      },
      onAdd: (broadcast) => {
        heard.push(`add ${broadcast.namespace.join('/')}`)
        behaviour.onAdd?.(broadcast.namespace)
      },
      onRemove: (broadcast) => {
        heard.push(`remove ${broadcast.namespace.join('/')}`)
        behaviour.onRemove?.(broadcast.namespace)
      }
    },
    () => closed
  )
  const close = async () => {
    closed = true
    await watch.close()
    const all = [...played.values()]
    played.clear()
    await Promise.all(all.map((broadcast) => broadcast.dispose()))
  }
  return { heard, broadcasts, played, close, followed }
}

function arrivingAfterClose(event: NamespaceEvent): { watch: MoqNamespaceWatch; arrive(): void } {
  let arrive = () => {}
  const arrived = new Promise<void>((resolve) => {
    arrive = resolve
  })
  const watch = {
    async *[Symbol.asyncIterator]() {
      await arrived
      yield event
    },
    close: async () => {}
  } as unknown as MoqNamespaceWatch
  return { watch, arrive }
}

function failing(error: Error): MoqNamespaceWatch {
  return {
    async *[Symbol.asyncIterator]() {
      throw error
    },
    close: async () => {}
  } as unknown as MoqNamespaceWatch
}

function throwsForBob(error: Error): (namespace: string[]) => undefined {
  return (namespace) => {
    if (namespace.at(-1) === 'bob') {
      throw error
    }
    return undefined
  }
}

test('a bot announced in the room is reported present before it is filtered and played', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { heard } = await following(fake)

  // Act
  fake.watches[0].announce(TRANSCRIBER)
  fake.watches[0].announce(ALICE)
  await settle()

  // Assert: a member is no bot
  expect(heard).toEqual([
    'bot transcriber true',
    'filter app/room/bots/transcriber',
    'add app/room/bots/transcriber',
    'filter app/room/alice',
    'add app/room/alice'
  ])
})

test('a bot withdrawn from the room is reported absent before it is removed', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { heard } = await following(fake)
  fake.watches[0].announce(TRANSCRIBER)
  await settle()
  heard.length = 0

  // Act
  fake.watches[0].withdraw(TRANSCRIBER)
  await settle()

  // Assert
  expect(heard).toEqual(['bot transcriber false', 'remove app/room/bots/transcriber'])
})

test('a bot announced again is reported present again without being reported absent', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { heard } = await following(fake)
  fake.watches[0].announce(TRANSCRIBER)
  await settle()
  heard.length = 0

  // Act
  fake.watches[0].announce(TRANSCRIBER)
  await settle()

  // Assert
  expect(heard).toEqual([
    'bot transcriber true',
    'remove app/room/bots/transcriber',
    'filter app/room/bots/transcriber',
    'add app/room/bots/transcriber'
  ])
})

test('a bot the filter excludes is reported but not played', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { heard } = await following(fake, { filter: (namespace) => namespace.length === 3 })

  // Act
  fake.watches[0].announce(TRANSCRIBER)
  fake.watches[0].announce(ALICE)
  fake.watches[0].withdraw(TRANSCRIBER)
  await settle()

  // Assert
  expect(heard).toEqual([
    'bot transcriber true',
    'filter app/room/bots/transcriber',
    'filter app/room/alice',
    'add app/room/alice',
    'bot transcriber false'
  ])
})

test('a bot this session published is reported but neither filtered nor played', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  noteOwnBroadcast(fake.session, TRANSCRIBER)
  const { heard } = await following(fake)

  // Act
  fake.watches[0].announce(TRANSCRIBER)
  await settle()

  // Assert
  expect(heard).toEqual(['bot transcriber true'])
})

test('an onBotChange that throws is reported and the bot is still filtered and played', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const error = new Error('onBotChange bug')
  const { heard } = await following(fake, {
    onBotChange: () => {
      throw error
    }
  })

  // Act
  fake.watches[0].announce(TRANSCRIBER)
  fake.watches[0].announce(ALICE)
  fake.watches[0].withdraw(ALICE)
  await settle()

  // Assert
  expect(reported).toEqual([error])
  expect(heard).toEqual([
    'bot transcriber true',
    'filter app/room/bots/transcriber',
    'add app/room/bots/transcriber',
    'filter app/room/alice',
    'add app/room/alice',
    'remove app/room/alice'
  ])
})

test('a namespace announced again is removed and added anew', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { heard } = await following(fake)
  fake.watches[0].announce(ALICE)
  await settle()

  // Act
  fake.watches[0].announce(ALICE)
  await settle()

  // Assert
  expect(heard).toEqual([
    'filter app/room/alice',
    'add app/room/alice',
    'remove app/room/alice',
    'filter app/room/alice',
    'add app/room/alice'
  ])
})

test('a filter that throws is reported, its namespace is not played and later events are still delivered', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const error = new Error('filter bug')
  const filter = throwsForBob(error)
  const { heard } = await following(fake, { filter: (namespace) => filter(namespace) ?? true })

  // Act
  fake.watches[0].announce(BOB)
  fake.watches[0].announce(ALICE)
  fake.watches[0].withdraw(ALICE)
  await settle()

  // Assert
  expect(reported).toEqual([error])
  expect(heard).toEqual(['filter app/room/bob', 'filter app/room/alice', 'add app/room/alice', 'remove app/room/alice'])
})

test('an onAdd that throws is reported and later events are still delivered', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const error = new Error('onAdd bug')
  const { heard } = await following(fake, { onAdd: throwsForBob(error) })

  // Act
  fake.watches[0].announce(BOB)
  fake.watches[0].announce(ALICE)
  fake.watches[0].withdraw(ALICE)
  await settle()

  // Assert
  expect(reported).toEqual([error])
  expect(heard).toEqual([
    'filter app/room/bob',
    'add app/room/bob',
    'filter app/room/alice',
    'add app/room/alice',
    'remove app/room/alice'
  ])
})

test('a broadcast whose onAdd threw is still disposed of and removed when its namespace is withdrawn', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { heard, broadcasts } = await following(fake, { onAdd: throwsForBob(new Error('onAdd bug')) })
  fake.watches[0].announce(BOB)
  await settle()

  // Act
  fake.watches[0].withdraw(BOB)
  await settle()

  // Assert
  expect(broadcasts.map((broadcast) => broadcast.disposed)).toEqual([true])
  expect(heard).toEqual(['filter app/room/bob', 'add app/room/bob', 'remove app/room/bob'])
})

test('an onRemove that throws is reported, the removal stands and later events are still delivered', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const error = new Error('onRemove bug')
  const { heard } = await following(fake, { onRemove: throwsForBob(error) })
  fake.watches[0].announce(BOB)
  await settle()
  heard.length = 0

  // Act
  fake.watches[0].withdraw(BOB)
  fake.watches[0].announce(BOB)
  fake.watches[0].announce(ALICE)
  fake.watches[0].withdraw(ALICE)
  await settle()

  // Assert: bob, announced again, is added without a second removal
  expect(reported).toEqual([error])
  expect(heard).toEqual([
    'remove app/room/bob',
    'filter app/room/bob',
    'add app/room/bob',
    'filter app/room/alice',
    'add app/room/alice',
    'remove app/room/alice'
  ])
})

test('a played namespace is removed when it is withdrawn although the filter now excludes it', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  let accepting = true
  let filtered = 0
  const { heard, broadcasts } = await following(fake, {
    filter: () => {
      filtered += 1
      return accepting
    }
  })
  fake.watches[0].announce(ALICE)
  await settle()
  accepting = false

  // Act
  fake.watches[0].withdraw(ALICE)
  await settle()

  // Assert: the filter was asked about the announcement only
  expect(filtered).toBe(1)
  expect(broadcasts.map((broadcast) => broadcast.disposed)).toEqual([true])
  expect(heard).toEqual(['filter app/room/alice', 'add app/room/alice', 'remove app/room/alice'])
})

test('a dispose that rejects is logged, still removes the broadcast and the watch goes on', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'error')
  const { heard } = await following(fake, {
    dispose: async (namespace) => {
      if (namespace.at(-1) === 'bob') {
        throw new Error('dispose failed')
      }
    }
  })
  fake.watches[0].announce(BOB)
  await settle()
  heard.length = 0

  // Act
  fake.watches[0].withdraw(BOB)
  fake.watches[0].announce(ALICE)
  await settle()

  // Assert: the SDK's own failure is logged, not reported as the page's
  expect(logged.map(({ message, fields }) => [message, fields.track_namespace, fields.error])).toEqual([
    ['disposing of a broadcast failed', 'app/room/bob', 'dispose failed']
  ])
  expect(reported).toEqual([])
  expect(heard).toEqual(['remove app/room/bob', 'filter app/room/alice', 'add app/room/alice'])
})

test('a broadcast that fails to start is logged and a later announcement is still played', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'error')
  const { heard } = await following(fake, { play: throwsForBob(new Error('play failed')) })

  // Act
  fake.watches[0].announce(BOB)
  fake.watches[0].announce(ALICE)
  await settle()

  // Assert
  expect(logged.map(({ message, fields }) => [message, fields.track_namespace, fields.error])).toEqual([
    ['playing a broadcast failed', 'app/room/bob', 'play failed']
  ])
  expect(reported).toEqual([])
  expect(heard).toEqual(['filter app/room/bob', 'filter app/room/alice', 'add app/room/alice'])
})

test('a close during the disposal of a namespace announced again plays nothing more', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  let disposed = () => {}
  let pending = false
  const watching = await following(fake, {
    dispose: async () => {
      if (pending) {
        return
      }
      pending = true
      await new Promise<void>((resolve) => {
        disposed = resolve
      })
    }
  })
  fake.watches[0].announce(ALICE)
  await settle()
  fake.watches[0].announce(ALICE)
  await settle()

  // Act
  const closing = watching.close()
  disposed()
  await closing
  await settle()

  // Assert: neither a second onAdd nor, after close, an onRemove
  expect(watching.heard).toEqual(['filter app/room/alice', 'add app/room/alice'])
  expect(watching.played.size).toBe(0)
  expect(watching.broadcasts.map((broadcast) => broadcast.disposed)).toEqual([true])
})

test('a close from inside the filter plays nothing for that namespace or after it', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const watching: Following = await following(fake, {
    filter: () => {
      void watching.close()
      return true
    }
  })

  // Act
  fake.watches[0].announce(ALICE)
  fake.watches[0].announce(BOB)
  await settle()

  // Assert
  expect(watching.heard).toEqual(['filter app/room/alice'])
  expect(watching.broadcasts).toEqual([])
  expect(watching.played.size).toBe(0)
})

test('a bot announcement read after close is neither reported nor played', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { watch, arrive } = arrivingAfterClose({ kind: 'announced', namespace: TRANSCRIBER })
  const watching = await following(fake, {}, watch)
  await watching.close()

  // Act
  arrive()
  await watching.followed

  // Assert
  expect(watching.heard).toEqual([])
  expect(watching.broadcasts).toEqual([])
})

test('a watch that fails is logged and the following ends without rejecting', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'error')

  // Act
  const watching = await following(fake, {}, failing(new Error('session closed')))

  // Assert
  await expect(watching.followed).resolves.toBeUndefined()
  expect(logged.map(({ message, fields }) => [message, fields.error])).toEqual([
    ['watching broadcasts failed', 'session closed']
  ])
  expect(reported).toEqual([])
})

test('a watch whose session closes ends without a failure log', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const logged: LogRecord[] = []
  setSdkLogSink((record) => logged.push(record), 'error')

  // Act
  const watching = await following(fake, {}, failing(new SessionClosedError({ code: 1, reason: 'lost' })))

  // Assert
  await expect(watching.followed).resolves.toBeUndefined()
  expect(logged).toEqual([])
})
