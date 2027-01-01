import { expect, test } from '@playwright/test'
import { CallStates, type CallStateUpdate, parseState } from './callStates'
import { FakeTextTrackSession } from './player/testing/fakeTextTrackSession'
import { settle } from '../testing/settle'

const CALL = ['app', 'room', 'phone', 'abc']

function following(fake: FakeTextTrackSession): { updates: CallStateUpdate[]; states: CallStates; run: Promise<void> } {
  const updates: CallStateUpdate[] = []
  const states = new CallStates(fake.session, CALL, (update) => updates.push(update))
  return { updates, states, run: states.run() }
}

test('the states are read from the current group until the call ends', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { updates, run } = following(fake)
  await settle()
  const [subscription] = fake.open('call')

  // Act
  subscription.deliver(3n, '{"state":"ringing"}')
  subscription.deliver(4n, '{"state":"ended","reason":"486"}')
  await run

  // Assert
  expect(updates).toEqual([
    { state: 'ringing', reason: undefined },
    { state: 'ended', reason: '486' }
  ])
})

test('the track is subscribed again until the gateway publishes it', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.absent = true
  const { updates, states } = following(fake)
  await settle()

  // Act
  fake.absent = false
  await new Promise((resolve) => setTimeout(resolve, 600))
  fake.open('call')[0].deliver(0n, '{"state":"dialing"}')
  await settle()

  // Assert
  expect(updates).toEqual([{ state: 'dialing', reason: undefined }])
  await states.close()
})

test('a relay that waits for the gateway answers the SUBSCRIBE once the track is published', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const { updates, states } = following(fake)
  await settle()
  const heldBeforePublishing = fake.heldCount

  // Act
  fake.appear()
  await settle()
  fake.open('call')[0].deliver(0n, '{"state":"dialing"}')
  await settle()

  // Assert
  expect(heldBeforePublishing).toBe(1)
  expect(updates).toEqual([{ state: 'dialing', reason: undefined }])
  await states.close()
})

test('a SUBSCRIBE whose rendezvous timed out is sent again at once', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const { states } = following(fake)
  await settle()

  // Act
  fake.timeOutHeld()
  await settle()

  // Assert
  expect(fake.heldCount).toBe(1)
  await states.close()
})

test('a SUBSCRIBE the relay answers after close is unsubscribed', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const { states, run } = following(fake)
  await settle()

  // Act
  await states.close()
  fake.appear()
  await run

  // Assert
  expect(fake.subscriptions.map((subscription) => subscription.closed)).toEqual([true])
})

test('a track that ends without ended ends the call with gateway', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { updates, run } = following(fake)
  await settle()
  const [subscription] = fake.open('call')
  subscription.deliver(0n, '{"state":"answered"}')
  await settle()

  // Act
  subscription.end({ code: 'INTERNAL_ERROR', reason: '' })
  await run

  // Assert
  expect(updates).toEqual([
    { state: 'answered', reason: undefined },
    { state: 'ended', reason: 'gateway' }
  ])
})

test('an object that is not a state is skipped', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  const { updates, states } = following(fake)
  await settle()
  const [subscription] = fake.open('call')

  // Act
  subscription.deliver(0n, 'not json')
  subscription.deliver(1n, '{"state":"ringing"}')
  await settle()

  // Assert
  expect(updates).toEqual([{ state: 'ringing', reason: undefined }])
  await states.close()
})

test('a session that closes before the first state ends the call with gateway', async () => {
  // Arrange
  const fake = new FakeTextTrackSession()
  fake.absent = true
  fake.holdsForPublisher = true
  const { updates, states } = following(fake)
  await settle()

  // Act
  fake.sessionOpen = false
  fake.timeOutHeld()
  await settle()

  // Assert: no further SUBSCRIBE waits for the gateway
  expect(updates).toEqual([{ state: 'ended', reason: 'gateway' }])
  expect(fake.heldCount).toBe(0)
  await states.close()
})

test('a state is a known name with a reason only when it is a string', () => {
  // Act / Assert
  expect(parseState('{"state":"ended","reason":"hangup"}')).toEqual({ state: 'ended', reason: 'hangup' })
  expect(parseState('{"state":"ended","reason":486}')).toEqual({ state: 'ended', reason: undefined })
  expect(parseState('{"state":"held"}')).toBeUndefined()
  expect(parseState('[]')).toBeUndefined()
  expect(parseState('null')).toBeUndefined()
})
