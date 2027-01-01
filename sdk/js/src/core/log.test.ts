import { expect, test } from '@playwright/test'
import type { LogRecord } from './init'
import { type WorkerLogMessage, bindLogToken, forwardSdkLog, receiveWorkerLog, sdkLog, setSdkLogSink } from './log'

function sinkAt(level: LogRecord['level']): LogRecord[] {
  const records: LogRecord[] = []
  setSdkLogSink((record) => records.push(record), level)
  return records
}

function tokenSinkAt(level: LogRecord['level']): (string | undefined)[] {
  const tokens: (string | undefined)[] = []
  setSdkLogSink((_record, token) => tokens.push(token), level)
  return tokens
}

test('a log below the sink level is not handed to it', () => {
  const records = sinkAt('warn')

  forwardSdkLog(undefined, 'info', 'moq-wasm::media::live_player', 'adaptive quality changed')
  forwardSdkLog(undefined, 'error', 'moq-wasm::media::live_player', 'catalog failed')

  expect(records.map(({ level, message }) => [level, message])).toEqual([['error', 'catalog failed']])
})

test('fields that are not a string, number or boolean are flattened', () => {
  const records = sinkAt('info')

  forwardSdkLog(undefined, 'info', 'moq-wasm::media::video_decoder', 'decoder configure failed', {
    error: new Error('codec unsupported'),
    group_id: 4n,
    config: { codec: 'avc1.42e01f' },
    rendition: 1
  })

  expect(records[0]).toMatchObject({
    target: 'moq-wasm::media::video_decoder',
    message: 'decoder configure failed',
    fields: { error: 'codec unsupported', group_id: '4', config: '{"codec":"avc1.42e01f"}', rendition: 1 }
  })
})

test("a worker's log message reaches the sink and other messages do not", () => {
  const records = sinkAt('info')
  const message: WorkerLogMessage = {
    type: 'log',
    level: 'warn',
    target: 'moq-wasm::media::audio_decoder',
    message: 'decoder error',
    fields: { error: 'closed' }
  }

  const log = receiveWorkerLog(message, undefined)
  const frame = receiveWorkerLog({ type: 'frame' }, undefined)

  expect([log, frame]).toEqual([true, false])
  expect(records).toMatchObject([{ level: 'warn', message: 'decoder error', fields: { error: 'closed' } }])
})

test('sdkLog writes one console line with its fields and hands the record to the sink', () => {
  const records = sinkAt('info')
  const lines: unknown[][] = []
  const originalInfo = console.info
  console.info = (...args: unknown[]) => lines.push(args)

  try {
    sdkLog(undefined, 'info', 'moq-wasm::core::session', 'session established', {
      transport: 'webtransport',
      duration_ms: 12
    })
  } finally {
    console.info = originalInfo
  }

  expect(lines).toEqual([['[moq-wasm::core::session] session established transport=webtransport duration_ms=12']])
  expect(records).toMatchObject([{ message: 'session established', fields: { transport: 'webtransport' } }])
})

test("a session's log goes to the sink with the session's newest token", () => {
  const tokens = tokenSinkAt('info')
  const session = {}
  let token = 'jwt-a'
  bindLogToken(session, () => token)
  const workerMessage: WorkerLogMessage = {
    type: 'log',
    level: 'info',
    target: 'moq-wasm::media::video_encoder',
    message: 'configured',
    fields: {}
  }

  forwardSdkLog(session, 'info', 'moq-wasm::media::live_player', 'catalog received')
  token = 'jwt-b'
  receiveWorkerLog(workerMessage, session)

  expect(tokens).toEqual(['jwt-a', 'jwt-b'])
})

test('a log of no session, or of a session without a token, goes without one', () => {
  const tokens = tokenSinkAt('info')
  const session = {}
  bindLogToken(session, () => undefined)

  forwardSdkLog(undefined, 'info', 'moq-wasm::media::player_controls', 'playout buffer changed')
  forwardSdkLog(session, 'info', 'moq-wasm::media::live_player', 'catalog received')
  forwardSdkLog({}, 'info', 'moq-wasm::media::live_player', 'catalog received')

  expect(tokens).toEqual([undefined, undefined, undefined])
})
