const MICROS_PER_MILLI = 1_000
/// Late packets in a row after which the playout follows the publisher's
/// clock again.
export const RESYNC_AFTER_LATE = 10
/// How far back the earliest arrival is looked for. A burst released after a
/// stall arrives in time for its newest packets, so it moves nothing; a
/// publisher that fell behind for good moves the playout once its earlier
/// arrivals age out.
export const ARRIVAL_WINDOW_MS = 2_000
/// Concealed frames in a row after which the playout goes quiet: it keeps
/// its clock but plays nothing until a packet arrives, as when the publisher
/// stops sending.
export const QUIET_AFTER_CONCEALED = 10

export type DredPacket = { captureMicros: number; durationMicros: number; packet: Uint8Array }

/// What plays for the frame at `captureMicros`: its own packet, the frame
/// rebuilt from the DRED of a later packet that starts `offsetMicros` after
/// it, or concealment.
export type DredFrame = { captureMicros: number; durationMicros: number } & (
  | { kind: 'packet'; packet: Uint8Array }
  | { kind: 'recover'; from: Uint8Array; offsetMicros: number }
  | { kind: 'conceal' }
)

type Playout = { nextMicros: number; offsetMs: number; frameMicros: number }

/// Holds the packets of an Opus track with DRED and decides, frame by frame
/// at its playout time, what plays. Frame `captureMicros` is due at
/// `captureMicros / 1000 + offsetMs`. The offset starts at the first
/// packet's arrival plus `delayMs`, so a packet up to `delayMs` later than
/// that one still plays, and a lost frame is rebuilt from a packet up to
/// `delayMs` after it, which the DRED of a publisher encoding `delayMs` of
/// redundancy reaches.
export class DredJitterBuffer {
  private readonly pending: DredPacket[] = []
  private readonly arrivals: { atMs: number; offsetMs: number }[] = []
  private playout: Playout | undefined
  private lateInRow = 0
  private concealedInRow = 0

  constructor(private readonly delayMs: number) {}

  push(packet: DredPacket, arrivedAtMs: number): void {
    this.arrivals.push({ atMs: arrivedAtMs, offsetMs: arrivedAtMs - packet.captureMicros / MICROS_PER_MILLI })
    while (this.arrivals[0].atMs < arrivedAtMs - ARRIVAL_WINDOW_MS) {
      this.arrivals.shift()
    }
    const playout = (this.playout ??= {
      nextMicros: packet.captureMicros,
      offsetMs: this.earliestOffsetMs() + this.delayMs,
      frameMicros: packet.durationMicros
    })
    if (packet.captureMicros < playout.nextMicros - playout.frameMicros / 2) {
      this.lateInRow += 1
      if (this.lateInRow >= RESYNC_AFTER_LATE) {
        this.resync(playout, arrivedAtMs)
      }
      return
    }
    this.lateInRow = 0
    const at = this.pending.findIndex((held) => held.captureMicros > packet.captureMicros - packet.durationMicros / 2)
    if (at >= 0 && this.pending[at].captureMicros < packet.captureMicros + packet.durationMicros / 2) {
      return
    }
    this.pending.splice(at < 0 ? this.pending.length : at, 0, packet)
  }

  /// When the next frame is due; undefined while nothing will play until a
  /// packet arrives.
  nextDueMs(): number | undefined {
    const playout = this.playout
    if (!playout || (this.pending.length === 0 && this.concealedInRow >= QUIET_AFTER_CONCEALED)) {
      return undefined
    }
    return playout.nextMicros / MICROS_PER_MILLI + playout.offsetMs
  }

  /// The frames due by `nowMs` that play, in capture order.
  take(nowMs: number): DredFrame[] {
    const frames: DredFrame[] = []
    const playout = this.playout
    while (playout && playout.nextMicros / MICROS_PER_MILLI + playout.offsetMs <= nowMs) {
      const frame = this.decide(playout)
      if (frame.kind !== 'conceal' || this.concealedInRow <= QUIET_AFTER_CONCEALED) {
        frames.push(frame)
      }
    }
    return frames
  }

  reset(): void {
    this.pending.length = 0
    this.arrivals.length = 0
    this.playout = undefined
    this.lateInRow = 0
    this.concealedInRow = 0
  }

  private decide(playout: Playout): DredFrame {
    const captureMicros = playout.nextMicros
    const next = this.pending[0]
    if (next && next.captureMicros < captureMicros + playout.frameMicros / 2) {
      this.pending.shift()
      this.concealedInRow = 0
      playout.frameMicros = next.durationMicros
      playout.nextMicros = next.captureMicros + next.durationMicros
      return {
        kind: 'packet',
        captureMicros: next.captureMicros,
        durationMicros: next.durationMicros,
        packet: next.packet
      }
    }
    const durationMicros = playout.frameMicros
    playout.nextMicros += durationMicros
    const offsetMicros = next && next.captureMicros - captureMicros
    if (offsetMicros !== undefined && offsetMicros <= this.delayMs * MICROS_PER_MILLI) {
      this.concealedInRow = 0
      return { kind: 'recover', captureMicros, durationMicros, from: next.packet, offsetMicros }
    }
    this.concealedInRow += 1
    return { kind: 'conceal', captureMicros, durationMicros }
  }

  /// Moves the playout to the earliest arrival of the last
  /// `ARRIVAL_WINDOW_MS` plus the delay when that is later by more than a
  /// frame, and back to the frame due now on that clock.
  private resync(playout: Playout, nowMs: number): void {
    this.lateInRow = 0
    const offsetMs = this.earliestOffsetMs() + this.delayMs
    if (offsetMs <= playout.offsetMs + playout.frameMicros / MICROS_PER_MILLI) {
      return
    }
    playout.offsetMs = offsetMs
    const dueMicros = (nowMs - offsetMs) * MICROS_PER_MILLI
    if (dueMicros < playout.nextMicros) {
      playout.nextMicros -= playout.frameMicros * Math.floor((playout.nextMicros - dueMicros) / playout.frameMicros)
    }
    this.concealedInRow = 0
  }

  private earliestOffsetMs(): number {
    return Math.min(...this.arrivals.map(({ offsetMs }) => offsetMs))
  }
}
