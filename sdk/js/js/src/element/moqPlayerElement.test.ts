import { expect, test } from '@playwright/test'
import type { MoqPlayerElement } from './moqPlayerElement'

const SOURCE = 'https://relay.example/live'
const NAMESPACE = 'live'

/// The element members `attributeChangedCallback` and `restart` read; the unit tests
/// run in Node, so `setAttribute` reports a change the way a browser does.
class FakeElement {
  readonly attributes = new Map<string, string>()
  isConnected = true

  getAttribute(name: string): string | null {
    return this.attributes.get(name) ?? null
  }

  hasAttribute(name: string): boolean {
    return this.attributes.has(name)
  }

  setAttribute(name: string, value: string): void {
    const oldValue = this.getAttribute(name)
    this.attributes.set(name, value)
    const callback = (
      this as unknown as {
        attributeChangedCallback?: (name: string, oldValue: string | null, newValue: string | null) => void
      }
    ).attributeChangedCallback
    callback?.call(this, name, oldValue, value)
  }

  dispatchEvent(): boolean {
    return true
  }
}

type Watch = {
  target: { source: unknown; namespace: string[]; token: unknown; tracks: unknown }
  player: { dispose: () => Promise<void> }
  ownedSession: undefined
  sessionEnded?: boolean
}

/// The private members the tests arrange and await.
type Internals = {
  watch: Watch
  work: Promise<void>
  restart: () => Promise<void>
}

let disposed = 0

function watching(sessionEnded: boolean): Watch {
  return {
    target: { source: SOURCE, namespace: [NAMESPACE], token: undefined, tracks: undefined },
    player: {
      dispose: async () => {
        disposed += 1
      }
    },
    ownedSession: undefined,
    sessionEnded
  }
}

async function createElement(): Promise<MoqPlayerElement> {
  ;(globalThis as Record<string, unknown>).HTMLElement = FakeElement
  const { MoqPlayerElement: Element } = await import('./moqPlayerElement')
  return new Element()
}

test.beforeEach(() => {
  disposed = 0
})

test('a src attribute set to the same value after the session ended restarts playback', async () => {
  // Arrange: the element watches a session that ended
  const element = await createElement()
  const internals = element as unknown as Internals
  internals.watch = watching(true)
  const restarts: string[] = []
  internals.restart = async () => {
    restarts.push('restart')
  }
  element.setAttribute('src', SOURCE)
  await internals.work
  restarts.length = 0

  // Act
  element.setAttribute('src', SOURCE)
  await internals.work

  // Assert: the same value restarts, so the ended session is replaced
  expect(restarts).toEqual(['restart'])
})

test('a src attribute set to the same value on a live session does not reconnect', async () => {
  // Arrange: the element plays a live session
  const element = await createElement()
  const internals = element as unknown as Internals
  const attributes = (element as unknown as FakeElement).attributes
  attributes.set('src', SOURCE)
  attributes.set('namespace', NAMESPACE)
  const watch = watching(false)
  internals.watch = watch

  // Act
  element.setAttribute('src', SOURCE)
  await internals.work

  // Assert: the same target keeps its player, without closing the session
  expect(element.player).toBe(watch.player)
  expect(disposed).toBe(0)
})
