export class KeyFrameWait {
  private state: 'waiting' | 'decoding' | 'cut' = 'waiting'

  get waiting(): boolean {
    return this.state !== 'decoding'
  }

  cut(): void {
    this.state = 'cut'
  }

  keyFrameDecoded(): void {
    this.state = 'decoding'
  }

  deltaDropped(): boolean {
    if (this.state !== 'cut') {
      return false
    }
    this.state = 'waiting'
    return true
  }
}
