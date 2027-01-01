// BroadcastCatalog: `start` and `close` while SUBSCRIBEs are answered, refused, or held.
// Handwritten, because the class is async: one action is one stretch between two `await`s.
// The unanswered SUBSCRIBE is kept per session and namespace, so a replacement `BroadcastCatalog`
// behaves as `close` then `start`.
// models: sdk/js/src/media/player/broadcastCatalog.ts

// `queued` awaits the answer to the SUBSCRIBE before it, `sent` the relay's answer, `waiting` the
// retry after an absent publisher. `held`: sent with a rendezvous timeout, so the relay may hold it.
type Stage = 'free' | 'queued' | 'sent' | 'subscribed' | 'waiting'
type Slot = 0 | 1 | 2
type Attempt = { stage: Stage; generation: number; held: boolean }

const LAST_GENERATION = 5
const free = (): Attempt => ({ stage: 'free', generation: 0, held: false })

let attempts: Attempt[] = [free(), free(), free()]
let generation = 0
let starting = false
let latest: 'none' | 'catalog' | 'absent' = 'none'

export const start = () => {
  const slot = attempts.findIndex(({ stage }) => stage === 'free')
  if (starting || slot < 0 || generation >= LAST_GENERATION) return
  generation += 1
  starting = true
  const unanswered = attempts.find(({ stage }) => stage === 'sent')
  if (!unanswered) {
    attempts[slot] = { stage: 'sent', generation, held: false }
    return
  }
  if (unanswered.held) latest = 'absent'
  attempts[slot] = { stage: 'queued', generation, held: unanswered.held }
}

export const send = (slot: Slot) => {
  const attempt = attempts[slot]
  if (attempt.stage !== 'queued' || attempts.some(({ stage }) => stage === 'sent')) return
  if (attempt.generation === generation) attempt.stage = 'sent'
  else attempts[slot] = free()
}

export const close = () => {
  if (generation >= LAST_GENERATION) return
  starting = false
  generation += 1
  latest = 'none'
  attempts = attempts.map((attempt) => (attempt.stage === 'subscribed' ? free() : attempt))
}

// The generation check runs before the first object can be read, so both are one step.
export const accept = (slot: Slot) => {
  const attempt = attempts[slot]
  if (attempt.stage !== 'sent') return
  if (attempt.generation === generation) attempt.stage = 'subscribed'
  else attempts[slot] = free()
}

export const refuse = (slot: Slot) => {
  const attempt = attempts[slot]
  if (attempt.stage !== 'sent') return
  if (attempt.generation === generation) {
    starting = false
    latest = 'none'
  }
  attempts[slot] = free()
}

export const reportAbsent = (slot: Slot) => {
  const attempt = attempts[slot]
  if (attempt.stage !== 'sent') return
  if (attempt.generation === generation) latest = 'absent'
  attempts[slot] = { stage: 'waiting', generation: attempt.generation, held: false }
}

export const retry = (slot: Slot) => {
  const attempt = attempts[slot]
  if (attempt.stage !== 'waiting') return
  if (attempt.generation !== generation) {
    attempts[slot] = free()
    return
  }
  const unanswered = attempts.some(({ stage }) => stage === 'sent')
  attempts[slot] = { stage: unanswered ? 'queued' : 'sent', generation, held: true }
}

export const deliver = (slot: Slot) => {
  if (attempts[slot].stage === 'subscribed') latest = 'catalog'
}

export const publisherLeaves = (slot: Slot) => {
  const attempt = attempts[slot]
  if (attempt.stage !== 'subscribed') return
  if (attempt.generation !== generation) {
    attempts[slot] = free()
    return
  }
  latest = 'absent'
  attempts[slot] = { stage: 'waiting', generation, held: false }
}

export const oneSubscription = () =>
  attempts.filter(({ stage }) => stage === 'sent' || stage === 'subscribed').length <= 1

// `listen` replays `latest`, so a stale one would reach the listeners of the next `start`.
export const stoppedCatalogReplaysNothing = () => starting || latest === 'none'

export const startedCatalogHasAnAttempt = () =>
  !starting || attempts.some((attempt) => attempt.stage !== 'free' && attempt.generation === generation)
