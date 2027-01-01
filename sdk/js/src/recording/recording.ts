import { sdkLog } from '../core/log'
import type { MoqSession } from '../core/session'
import { type RecordingToken, bearerHeaders } from './http'

const TARGET = 'moq-wasm::recording'
const OVERLAP_MS = 60_000

export type OpenRecordingOptions = {
  /// Sent as `Authorization: Bearer`. A function is called before each `publish` request,
  /// the renewals included.
  token?: RecordingToken
}

/// The recorder refused a request. `message` is the `error` code of its answer, such as `unauthorized`,
/// `invalid_token`, `forbidden`, `no_recording` (unknown or outside the token's scope),
/// `recording_not_finished`, `recording_not_moq`, `recording_unreadable`, `replay_busy` or `vts_unavailable` (the token
/// could not be verified);
/// one `status` covers several codes. An answer without a code gives a sentence naming the status.
export class RecorderError extends Error {
  constructor(
    readonly status: number,
    message: string
  ) {
    super(message)
  }
}

export function recorderError(status: number, body: { error?: unknown } | null): RecorderError {
  return new RecorderError(status, typeof body?.error === 'string' ? body.error : `the recorder answered ${status}`)
}

export type RecordingEnvironment = {
  fetch(url: string, init: RequestInit): Promise<Response>
  setTimeout(action: () => void, delayMs: number): number
  clearTimeout(timer: number | undefined): void
}

const PAGE: RecordingEnvironment = {
  fetch: (url, init) => fetch(url, init),
  setTimeout: (action, delayMs) => window.setTimeout(action, delayMs),
  clearTimeout: (timer) => window.clearTimeout(timer)
}

type PublishRequest = { url: string; token: RecordingToken | undefined }

/// Request replay of recording `id` of app `appId` (the first element of the recorded room's namespace)
/// and hold the stream open until `close()` or `session.closed`.
/// Renews every `renew_after_seconds` (closing the previous response 60 s later) and reopens immediately if a response ends on its own.
/// Rejects with `RecorderError` on HTTP rejection or `Error` on network/protocol failure.
export function openRecording(
  session: MoqSession,
  recorderUrl: string,
  appId: string,
  id: string,
  options: OpenRecordingOptions = {}
): Promise<Recording> {
  return Recording.open(session, { url: publishUrl(recorderUrl, appId, id), token: options.token }, PAGE)
}

export function publishUrl(recorderUrl: string, appId: string, id: string): string {
  const recording = `apps/${encodeURIComponent(appId)}/recordings/${encodeURIComponent(id)}`
  return `${recorderUrl.replace(/\/+$/, '')}/${recording}/publish`
}

export class Recording {
  /// Resolves once no answer is held: with `undefined` after `close()` or once the session
  /// closed, with the error when an answer ended and no new one could be opened.
  readonly closed: Promise<Error | undefined>
  private resolveClosed!: (error: Error | undefined) => void
  private isClosed = false
  private opening: AbortController | undefined
  private renewal: number | undefined
  private readonly retiring = new Map<Answer, number>()

  private constructor(
    /// The namespace prefix of the replay's broadcasts, for `session.watchNamespaces`.
    readonly prefix: string[],
    /// When the recording started, in Unix milliseconds: the replay's LOC Timestamps are media
    /// time since then, so a time of day is this plus a position.
    readonly startedAtMs: number,
    private current: Answer,
    private readonly request: PublishRequest,
    private readonly environment: RecordingEnvironment,
    private readonly session: Pick<MoqSession, 'closed'>
  ) {
    this.closed = new Promise((resolve) => {
      this.resolveClosed = resolve
    })
    this.hold(current)
    this.scheduleRenewal()
  }

  static async open(
    session: Pick<MoqSession, 'closed'>,
    request: PublishRequest,
    environment: RecordingEnvironment
  ): Promise<Recording> {
    const { prefix, startedAtMs, answer } = await openAnswer(request, environment, new AbortController())
    const recording = new Recording(prefix, startedAtMs, answer, request, environment, session)
    void session.closed.then(() => recording.close())
    return recording
  }

  close(): void {
    this.end(undefined)
  }

  private hold(answer: Answer): void {
    void answer.ended.then(() => {
      if (answer === this.current && !this.isClosed && !this.opening) {
        sdkLog(this.session, 'warn', TARGET, 'recording answer ended, opening a new one', { url: this.request.url })
        void this.renew()
      }
    })
  }

  private scheduleRenewal(): void {
    this.renewal = this.environment.setTimeout(() => void this.renew(), this.current.renewAfterMs)
  }

  private async renew(): Promise<void> {
    this.environment.clearTimeout(this.renewal)
    const opening = (this.opening = new AbortController())
    let next: Answer
    try {
      next = (await openAnswer(this.request, this.environment, opening)).answer
    } catch (error) {
      if (this.isClosed) {
        return
      }
      this.opening = undefined
      if (this.current.isEnded) {
        this.end(error instanceof Error ? error : new Error(String(error)))
      } else {
        sdkLog(this.session, 'warn', TARGET, 'recording answer renewal failed', { url: this.request.url, error })
      }
      return
    }
    if (this.isClosed) {
      return
    }
    this.opening = undefined
    const previous = this.current
    this.current = next
    this.hold(next)
    this.scheduleRenewal()
    const retirement = this.environment.setTimeout(() => {
      this.retiring.delete(previous)
      previous.close()
    }, OVERLAP_MS)
    this.retiring.set(previous, retirement)
  }

  private end(error: Error | undefined): void {
    if (this.isClosed) {
      return
    }
    this.isClosed = true
    this.environment.clearTimeout(this.renewal)
    this.opening?.abort()
    for (const [answer, retirement] of this.retiring) {
      this.environment.clearTimeout(retirement)
      answer.close()
    }
    this.retiring.clear()
    this.current.close()
    this.resolveClosed(error)
  }
}

class Answer {
  isEnded = false
  readonly ended: Promise<void>

  constructor(
    readonly renewAfterMs: number,
    private readonly controller: AbortController,
    reader: ReadableStreamDefaultReader<Uint8Array>
  ) {
    this.ended = readToEnd(reader).then(() => {
      this.isEnded = true
    })
  }

  close(): void {
    this.controller.abort()
  }
}

async function openAnswer(
  request: PublishRequest,
  environment: RecordingEnvironment,
  controller: AbortController
): Promise<{ prefix: string[]; startedAtMs: number; answer: Answer }> {
  const headers = await bearerHeaders(request.token)
  const response = await environment.fetch(request.url, {
    method: 'POST',
    headers,
    signal: controller.signal
  })
  if (!response.ok) {
    throw recorderError(response.status, await response.json().catch(() => ({})))
  }
  const reader = response.body!.getReader()
  try {
    const { prefix, renewAfterMs, startedAtMs } = parseDescription(await readLine(reader))
    return { prefix, startedAtMs, answer: new Answer(renewAfterMs, controller, reader) }
  } catch (error) {
    controller.abort()
    throw error
  }
}

async function readLine(reader: ReadableStreamDefaultReader<Uint8Array>): Promise<string> {
  const decoder = new TextDecoder()
  let text = ''
  while (!text.includes('\n')) {
    const { value, done } = await reader.read()
    if (done) {
      throw new Error('the recorder ended the answer before describing the replay')
    }
    text += decoder.decode(value, { stream: true })
  }
  return text.slice(0, text.indexOf('\n'))
}

function parseDescription(line: string): { prefix: string[]; renewAfterMs: number; startedAtMs: number } {
  const {
    namespace_prefix: prefix,
    renew_after_seconds: renewAfterSeconds,
    started_at_ms: startedAtMs
  } = JSON.parse(line)
  if (typeof prefix !== 'string' || !(renewAfterSeconds > 0) || typeof startedAtMs !== 'number') {
    throw new Error(`the recorder described the replay as ${line}`)
  }
  return { prefix: prefix.split('/'), renewAfterMs: renewAfterSeconds * 1_000, startedAtMs }
}

async function readToEnd(reader: ReadableStreamDefaultReader<Uint8Array>): Promise<void> {
  try {
    while (!(await reader.read()).done) {}
  } catch {}
}
