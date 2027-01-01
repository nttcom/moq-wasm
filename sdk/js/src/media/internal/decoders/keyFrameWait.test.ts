import { expect, test } from '@playwright/test'
import { KeyFrameWait } from './keyFrameWait'

test('deltas dropped while joining do not ask for a new group', () => {
  const wait = new KeyFrameWait()

  const asked = wait.deltaDropped()

  expect(wait.waiting).toBe(true)
  expect(asked).toBe(false)
})

test('a cut group asks for a new group once, at its first dropped delta', () => {
  const wait = new KeyFrameWait()
  wait.keyFrameDecoded()
  wait.cut()

  const asked = [wait.deltaDropped(), wait.deltaDropped(), wait.deltaDropped()]

  expect(wait.waiting).toBe(true)
  expect(asked).toEqual([true, false, false])
})

test('a keyframe ends the wait, and the next cut asks again', () => {
  const wait = new KeyFrameWait()
  wait.keyFrameDecoded()
  wait.cut()
  wait.deltaDropped()

  wait.keyFrameDecoded()
  const waitingAfterKeyFrame = wait.waiting
  wait.cut()
  const asked = wait.deltaDropped()

  expect(waitingAfterKeyFrame).toBe(false)
  expect(asked).toBe(true)
})
