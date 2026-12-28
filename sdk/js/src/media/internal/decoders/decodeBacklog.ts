/// How far a decoder is behind, from when each chunk still in its queue was submitted.
export class DecodeBacklog {
  private submittedAtMs: number[] = []

  submitted(atMs: number): void {
    this.submittedAtMs.push(atMs)
  }

  /// From the oldest to the newest submission still queued, so a still picture
  /// reads 0 and no capture timestamps are needed.
  lagMs(decodeQueueSize: number): number {
    this.submittedAtMs.splice(0, this.submittedAtMs.length - decodeQueueSize)
    return this.submittedAtMs.length < 2 ? 0 : this.submittedAtMs.at(-1)! - this.submittedAtMs[0]
  }
}
