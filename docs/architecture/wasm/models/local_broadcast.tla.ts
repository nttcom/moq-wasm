// LocalBroadcast for one source name: two `addSource` calls, `removeSource`, and `close`.
// Handwritten, because the class is async: one action is one stretch between two `await`s.
// `capture` and the audio processor are one stretch, as nothing is listed in either, and so are
// `encoding.close` and the release of the tracks. Raw tracks and event timelines are left out.
// models: sdk/js/src/media/localBroadcast.ts

// What an `addSource` call holds. Every one but `free` keeps the devices captured.
type Add = 'free' | 'capturing' | 'declaring' | 'listed' | 'closing'
type Slot = 0 | 1

let adds: Add[] = ['free', 'free']
let closed = false
// The slots the broadcast's one `close` waits for: a later call returns its promise.
let waited = [false, false]
let closeResolved = false

const slotIn = (add: Add) => adds.indexOf(add)

export const addSource = (slot: Slot) => {
  const taken = adds.some((add) => add === 'capturing' || add === 'declaring' || add === 'listed')
  if (closed || adds[slot] !== 'free' || taken) return
  adds[slot] = 'capturing'
}

// The capture, and the processor, resolve or reject.
export const captured = (slot: Slot, failed: boolean) => {
  if (adds[slot] !== 'capturing') return
  adds[slot] = failed || closed ? 'free' : 'declaring'
}

export const declared = (slot: Slot, failed: boolean) => {
  if (adds[slot] !== 'declaring') return
  adds[slot] = failed || closed ? 'free' : 'listed'
}

export const removeSource = () => {
  const slot = slotIn('listed')
  if (slot >= 0) adds[slot] = 'closing'
}

export const sourceClosed = (slot: Slot) => {
  if (adds[slot] === 'closing') adds[slot] = 'free'
}

export const close = () => {
  if (closed) return
  closed = true
  waited = adds.map((add) => add === 'listed' || add === 'closing')
  removeSource()
}

export const closeResolves = () => {
  if (closed && adds.every((add, slot) => !waited[slot] || add === 'free')) closeResolved = true
}

export const closedBroadcastListsNoSource = () => !closed || slotIn('listed') < 0

export const resolvedCloseLeavesNoSource = () => !closeResolved || (slotIn('listed') < 0 && slotIn('closing') < 0)
