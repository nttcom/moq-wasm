import type { MoqSession, TrackWriter } from 'moq-wasm'
import { getErrorMessage } from '../../utils/page'

export type ClipStatus = { state: string; rendered?: number; total?: number; error?: string }
/// An exported clip: `id` names it to the export service and `namespace` is
/// its broadcast.
export type Clip = { id: string; namespace: string }

/// Where the editor sends its program: `clip-export`'s HTTP API, or MoQT
/// requests on the relay for a `clip-export` the browser cannot reach.
export interface ExportService {
  /// Starts the export and resolves once it is taken: over MoQT, the request
  /// waits on the relay until `clip-export` takes it.
  export(program: unknown): Promise<Clip>
  replay(clip: Clip): Promise<void>
  /// The clip's states until it is done or failed.
  states(clip: Clip): AsyncIterable<ClipStatus>
}

const POLL_MS = 500
/// Consecutive failed polls before the export is reported lost.
const POLL_FAILURES = 10

export class HttpExport implements ExportService {
  constructor(private readonly base: string) {}

  async export(program: unknown): Promise<Clip> {
    const response = await fetch(`${this.base}/clips`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(program)
    })
    if (!response.ok) {
      throw new Error(`HTTP ${response.status}`)
    }
    return (await response.json()) as Clip
  }

  async replay(clip: Clip): Promise<void> {
    const response = await fetch(`${this.base}/clips/${clip.id}/play`, { method: 'POST' })
    if (!response.ok) {
      throw new Error(`HTTP ${response.status}`)
    }
  }

  /// Polls the clip's state; a few failed polls in a row are retried.
  async *states(clip: Clip): AsyncIterable<ClipStatus> {
    let failures = 0
    for (;;) {
      let state: ClipStatus
      try {
        state = (await (await fetch(`${this.base}/clips/${clip.id}`)).json()) as ClipStatus
        failures = 0
      } catch (error) {
        failures += 1
        if (failures >= POLL_FAILURES) {
          throw new Error(`書き出しサービスに届きません: ${getErrorMessage(error)}`)
        }
        await sleep(POLL_MS * failures)
        continue
      }
      yield state
      if (state.state === 'done' || state.state === 'failed') {
        return
      }
      await sleep(POLL_MS)
    }
  }
}

type JobStatus = ClipStatus & { job: string; namespace: string }

const STATUS_RETRY_MS = 500

/// Requests over MoQT: this page publishes `<prefix>/<page id>`/`requests`,
/// one group per request, and `clip-export` reports each clip's states on
/// `status` in the same namespace.
export class MoqtExport implements ExportService {
  private readonly namespace: string[]
  private requests: Promise<TrackWriter> | undefined
  /// Jobs asked to play again, whose status still ends with the last play.
  private readonly replayed = new Set<string>()

  constructor(
    private readonly session: MoqSession,
    prefix: string[]
  ) {
    this.namespace = [...prefix, crypto.randomUUID().replaceAll('-', '')]
  }

  async export(program: unknown): Promise<Clip> {
    const job = crypto.randomUUID().replaceAll('-', '')
    await this.send({ kind: 'export', job, program })
    for await (const status of this.jobStatuses(job)) {
      return { id: job, namespace: status.namespace }
    }
    throw new Error('書き出しサービスが依頼を受け取りません')
  }

  async replay(clip: Clip): Promise<void> {
    this.replayed.add(clip.id)
    await this.send({ kind: 'replay', job: clip.id })
  }

  async *states(clip: Clip): AsyncIterable<ClipStatus> {
    let replaying = this.replayed.delete(clip.id)
    for await (const status of this.jobStatuses(clip.id)) {
      const ended = status.state === 'done' || status.state === 'failed'
      if (replaying && ended) {
        continue
      }
      replaying = false
      yield status
      if (ended) {
        return
      }
    }
  }

  private async send(request: unknown): Promise<void> {
    this.requests ??= this.session.publishTrack(this.namespace, 'requests', { publish: true })
    const writer = await this.requests
    await writer.writeGroup(new TextEncoder().encode(JSON.stringify(request)))
  }

  /// The job's states from the start of the status track's current group,
  /// subscribing again until `clip-export` publishes the track.
  private async *jobStatuses(job: string): AsyncIterable<JobStatus> {
    for (;;) {
      let subscription
      try {
        subscription = await this.session.subscribeCurrentGroup(this.namespace, 'status')
      } catch {
        await sleep(STATUS_RETRY_MS)
        continue
      }
      try {
        for await (const object of subscription) {
          const status = JSON.parse(new TextDecoder().decode(object.objectPayload)) as JobStatus
          if (status.job === job) {
            yield status
          }
        }
      } finally {
        await subscription.close()
      }
      // The status track ended: `clip-export` restarted, and publishes it
      // again once it takes the requests anew.
      await sleep(STATUS_RETRY_MS)
    }
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms))
}
