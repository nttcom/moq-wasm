const MAX_BYTES = 64 * 1024 * 1024

type Entry<T> = { result: Promise<T>; bytes: number }

export class ReviewGroupStore<T> {
  private tracks: string | undefined
  private generation = 0
  private heldBytes = 0
  private readonly entries = new Map<bigint, Entry<T>>()

  constructor(private readonly bytesOf: (result: T) => number) {}

  fetched(tracks: string, groupId: bigint, fetch: (isCurrent: () => boolean) => Promise<T>): Promise<T> {
    if (tracks !== this.tracks) {
      this.clear()
      this.tracks = tracks
    }
    const held = this.entries.get(groupId)
    if (held) {
      return held.result
    }
    const generation = this.generation
    const entry: Entry<T> = { result: fetch(() => generation === this.generation), bytes: 0 }
    this.entries.set(groupId, entry)
    void entry.result.then(
      (result) => this.settle(groupId, entry, this.bytesOf(result)),
      () => this.settle(groupId, entry, 0)
    )
    return entry.result
  }

  clear(): void {
    this.generation += 1
    this.entries.clear()
    this.heldBytes = 0
    this.tracks = undefined
  }

  private settle(groupId: bigint, entry: Entry<T>, bytes: number): void {
    if (this.entries.get(groupId) !== entry) {
      return
    }
    if (bytes === 0) {
      this.entries.delete(groupId)
      return
    }
    entry.bytes = bytes
    this.heldBytes += bytes
    for (const [oldestGroupId, oldest] of this.entries) {
      if (this.heldBytes <= MAX_BYTES) {
        break
      }
      this.entries.delete(oldestGroupId)
      this.heldBytes -= oldest.bytes
    }
  }
}
