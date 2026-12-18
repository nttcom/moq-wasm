import { expect, test } from '@playwright/test'
import { ResponseLatency, formatLatency } from './responseLatency'

test('the first record of a new answer after the user final gives the response latency', () => {
  // Arrange
  const latency = new ResponseLatency()

  // Act
  latency.observe({ role: 'user', turn: 10 }, 1_000)
  const elapsed = latency.observe({ role: 'assistant', turn: 20 }, 1_350)

  // Assert
  expect(elapsed).toBe(350)
})

test('later records of the same answer do not measure the latency again', () => {
  // Arrange
  const latency = new ResponseLatency()
  latency.observe({ role: 'user', turn: 10 }, 1_000)

  // Act
  const first = latency.observe({ role: 'assistant', turn: 20 }, 1_200)
  const second = latency.observe({ role: 'assistant', turn: 20 }, 1_500)

  // Assert
  expect(first).toBe(200)
  expect(second).toBeUndefined()
})

test('a late sentence of the previous answer after a new user final is not taken for the reply', () => {
  // Arrange: the earlier answer was already showing when the user barged in
  const latency = new ResponseLatency()
  latency.observe({ role: 'assistant', turn: 100 }, 100)
  latency.observe({ role: 'user', turn: 10 }, 1_000)

  // Act: the previous answer's last sentence arrives, then the new answer starts
  const late = latency.observe({ role: 'assistant', turn: 100 }, 1_100)
  const reply = latency.observe({ role: 'assistant', turn: 200 }, 1_480)

  // Assert
  expect(late).toBeUndefined()
  expect(reply).toBe(480)
})

test('a greeting with no user final starts no measurement and its late sentences are skipped', () => {
  // Arrange
  const latency = new ResponseLatency()
  const greeting = latency.observe({ role: 'assistant', turn: 50 }, 10)

  // Act
  latency.observe({ role: 'user', turn: 10 }, 1_000)
  const lateGreeting = latency.observe({ role: 'assistant', turn: 50 }, 1_050)
  const reply = latency.observe({ role: 'assistant', turn: 60 }, 1_420)

  // Assert
  expect(greeting).toBeUndefined()
  expect(lateGreeting).toBeUndefined()
  expect(reply).toBe(420)
})

test('an interim user fragment neither starts nor clears the measurement', () => {
  // Arrange
  const latency = new ResponseLatency()

  // Act: an interim fragment before the final must not start the wait
  latency.observe({ role: 'user', turn: 10, interim: true }, 100)
  const noFinal = latency.observe({ role: 'assistant', turn: 20 }, 200)
  latency.observe({ role: 'user', turn: 10 }, 1_000)
  latency.observe({ role: 'user', turn: 10, interim: true }, 1_200)
  const reply = latency.observe({ role: 'assistant', turn: 30 }, 1_500)

  // Assert
  expect(noFinal).toBeUndefined()
  expect(reply).toBe(500)
})

test('reset forgets a pending user final so a reconnected bot greeting is not measured', () => {
  // Arrange
  const latency = new ResponseLatency()
  latency.observe({ role: 'user', turn: 10 }, 1_000)

  // Act
  latency.reset()
  const greeting = latency.observe({ role: 'assistant', turn: 500 }, 5_000)

  // Assert
  expect(greeting).toBeUndefined()
})

test('a new turn measured after a reset still measures the next reply', () => {
  // Arrange
  const latency = new ResponseLatency()
  latency.observe({ role: 'assistant', turn: 10 }, 100)
  latency.reset()

  // Act
  latency.observe({ role: 'user', turn: 20 }, 1_000)
  const reply = latency.observe({ role: 'assistant', turn: 20 }, 1_250)

  // Assert
  expect(reply).toBe(250)
})

test('a second user final restarts the wait', () => {
  // Arrange
  const latency = new ResponseLatency()
  latency.observe({ role: 'user', turn: 10 }, 1_000)

  // Act
  latency.observe({ role: 'user', turn: 11 }, 1_500)
  const reply = latency.observe({ role: 'assistant', turn: 20 }, 1_900)

  // Assert
  expect(reply).toBe(400)
})

test('formatLatency words milliseconds under a second and seconds after', () => {
  // Arrange / Act / Assert
  expect(formatLatency(0)).toBe('0 ms')
  expect(formatLatency(849.6)).toBe('850 ms')
  expect(formatLatency(999.4)).toBe('999 ms')
  expect(formatLatency(999.6)).toBe('1.00 s')
  expect(formatLatency(1_000)).toBe('1.00 s')
  expect(formatLatency(2_345)).toBe('2.35 s')
})
