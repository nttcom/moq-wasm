// TrackSubscriptions: the video subscription while it is subscribed, handed over to another
// rendition, paused, unsubscribed, and ended by the publisher.
// Handwritten, because the class is async: one action is one stretch between two `await`s.
// The caller runs `subscribe`, `open`, and the unsubscribes one at a time (`queueTrackChange`);
// hand-over, retire, pause, and PUBLISH_DONE come at any time. Priority is sent by the same
// `updates` chain as Forward and is left out. Queued updates only reconcile, so one flag stands
// for them.
// models: sdk/js/src/media/player/trackSubscriptions.ts
// models: sdk/js/src/media/player/videoSwitcher.ts

// `asked`: SUBSCRIBE unanswered. `ended`: the publisher ended it. `current` is the map entry,
// `next` the rendition of a pending switch.
type Relay = 'free' | 'asked' | 'open' | 'ended'
type Place = 'unheld' | 'current' | 'next' | 'retiring'
type Slot = 0 | 1 | 2
type Subscription = { relay: Relay; place: Place; forward: boolean }

const free = (): Subscription => ({ relay: 'free', place: 'unheld', forward: false })

let subscriptions: Subscription[] = [free(), free(), free()]
let paused = false
let queued = false
let sending: { slot: Slot | -1; forward: boolean } = { slot: -1, forward: false }
// The SUBSCRIBE the caller is waiting for.
let opening: { slot: Slot | -1; for: 'subscribe' | 'switch'; abandoned: boolean } = {
  slot: -1,
  for: 'subscribe',
  abandoned: false
}

const slotIn = (place: Place) => subscriptions.findIndex((subscription) => subscription.place === place)

// UNSUBSCRIBE of one the caller drops; a slot still being sent to stays referenced by `sending`.
const drop = (slot: number) => {
  if (sending.slot === slot) sending = { slot: -1, forward: false }
  subscriptions[slot] = free()
}

// The `done` listeners: `end()` for one the map or `retiring` holds, installed with it, and the
// switcher's for the pending `next`.
const end = (slot: Slot) => {
  if (subscriptions[slot].relay === 'ended' && subscriptions[slot].place !== 'unheld') drop(slot)
}

const ask = (reason: 'subscribe' | 'switch') => {
  const slot = subscriptions.findIndex(({ relay }) => relay === 'free')
  if (slot < 0) return
  subscriptions[slot] = { relay: 'asked', place: 'unheld', forward: !paused }
  opening = { slot: slot as Slot, for: reason, abandoned: false }
}

export const subscribe = () => {
  if (opening.slot !== -1 || slotIn('current') >= 0 || slotIn('next') >= 0) return
  ask('subscribe')
}

export const beginSwitch = () => {
  if (opening.slot !== -1 || slotIn('current') < 0 || slotIn('next') >= 0) return
  ask('switch')
}

// SUBSCRIBE_OK and what follows it up to the caller's next `await`. `endedAtOnce`: its
// PUBLISH_DONE is read before `open` returns.
export const answered = (endedAtOnce: boolean) => {
  const slot = opening.slot
  if (slot === -1) return
  const { abandoned } = opening
  const reason = opening.for
  opening = { slot: -1, for: 'subscribe', abandoned: false }
  subscriptions[slot].relay = endedAtOnce ? 'ended' : 'open'
  if (abandoned) {
    drop(slot)
    return
  }
  if (reason === 'switch') {
    subscriptions[slot].place = 'next'
  } else {
    subscriptions[slot].place = 'current'
    queued = true
  }
  end(slot)
}

export const publisherEnds = (slot: Slot) => {
  if (subscriptions[slot].relay !== 'open') return
  subscriptions[slot].relay = 'ended'
  end(slot)
}

// The first object of the next rendition that takes over.
export const handOver = () => {
  const next = slotIn('next')
  if (next < 0) return
  const previous = slotIn('current')
  if (previous >= 0) subscriptions[previous].place = 'retiring'
  subscriptions[next].place = 'current'
  queued = true
}

export const retire = () => {
  const slot = slotIn('retiring')
  if (slot >= 0) drop(slot)
}

// `beginReview` and a change of track give up the switch.
export const abandon = () => {
  if (opening.slot !== -1 && opening.for === 'switch') opening.abandoned = true
  const next = slotIn('next')
  if (next >= 0) drop(next)
}

export const unsubscribe = () => {
  if (opening.slot !== -1) return
  const current = slotIn('current')
  if (current >= 0) drop(current)
}

export const unsubscribeAll = () => {
  if (opening.slot !== -1) return
  for (const place of ['current', 'retiring'] as const) {
    const slot = slotIn(place)
    if (slot >= 0) drop(slot)
  }
  paused = false
  abandon()
}

export const pause = () => {
  if (paused) return
  paused = true
  queued = true
}

export const resume = () => {
  if (!paused) return
  paused = false
  queued = true
}

export const sendForward = () => {
  if (!queued || sending.slot !== -1) return
  queued = false
  const slot = slotIn('current')
  if (slot < 0 || subscriptions[slot].forward === !paused) return
  sending = { slot: slot as Slot, forward: !paused }
}

export const forwardSent = () => {
  if (sending.slot === -1) return
  subscriptions[sending.slot].forward = sending.forward
  sending = { slot: -1, forward: false }
}

export const everySubscriptionIsHeld = () =>
  subscriptions.every(({ relay, place }) => relay !== 'open' || place !== 'unheld')

export const noEndedSubscriptionIsHeld = () =>
  subscriptions.every(({ relay, place }) => relay !== 'ended' || place === 'unheld')

export const forwardSettles = () => {
  const current = slotIn('current')
  return queued || sending.slot !== -1 || current < 0 || subscriptions[current].forward === !paused
}
