const MICROS_PER_MILLI = 1_000

export type DredPacket = { captureMicros: number; durationMicros: number; packet: Uint8Array }

/// What plays for the frame at `captureMicros`: its own packet, or the frame
/// rebuilt from the DRED of a later packet that starts `offsetMicros` after
/// it.
export type DredFrame = { captureMicros: number; durationMicros: number } & (
  { kind: 'packet'; packet: Uint8Array } | { kind: 'recover'; from: Uint8Array; offsetMicros: number }
)

/// Fills the gaps before the packets of an Opus track with DRED as they
/// arrive. A packet plays at once, after the lost frames within `reachMs`
/// before it are rebuilt from its DRED in capture order; frames older than
/// `reachMs` are left out, and a packet older than the next expected frame
/// (late or duplicate) is dropped.
export class DredGapFiller {
  private nextMicros: number | undefined
  private frameMicros = 0

  constructor(private readonly reachMs: number) {}

  /// The frames `packet` plays now, in capture order.
  push(packet: DredPacket): DredFrame[] {
    if (!Number.isFinite(packet.captureMicros)) {
      return []
    }
    const half = packet.durationMicros / 2
    if (this.nextMicros !== undefined && packet.captureMicros < this.nextMicros - half) {
      return []
    }
    const frames: DredFrame[] = []
    if (this.nextMicros !== undefined && this.frameMicros > 0) {
      const reachMicros = this.reachMs * MICROS_PER_MILLI
      const endMicros = packet.captureMicros - half
      // Start at the first frame-grid point within reach instead of stepping
      // every frame from `nextMicros`, which a jump in the capture time would
      // turn into a near-endless loop.
      const first = Math.max(0, Math.floor((packet.captureMicros - reachMicros - this.nextMicros) / this.frameMicros))
      let previousLost: number | undefined
      for (let index = first; ; index += 1) {
        const lost = this.nextMicros + index * this.frameMicros
        if (!(lost < endMicros) || (previousLost !== undefined && lost <= previousLost)) {
          break
        }
        previousLost = lost
        const offsetMicros = packet.captureMicros - lost
        if (offsetMicros <= reachMicros) {
          frames.push({
            kind: 'recover',
            captureMicros: lost,
            durationMicros: this.frameMicros,
            from: packet.packet,
            offsetMicros
          })
        }
      }
    }
    frames.push({
      kind: 'packet',
      captureMicros: packet.captureMicros,
      durationMicros: packet.durationMicros,
      packet: packet.packet
    })
    this.frameMicros = packet.durationMicros
    this.nextMicros = packet.captureMicros + packet.durationMicros
    return frames
  }
}
