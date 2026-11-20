import type { MoqSession } from 'moq-wasm'

/// The ingest publishes each camera as `<namespace>/cam<N>` with these tracks.
export const FULL_TRACK = 'full'
export const PROXY_TRACK = 'proxy'
const TIMELINE_TRACK = 'full_timeline'
export const FRAME_MS = 1000 / 30
/// Proxy groups kept for scrubbing and stepping, about two minutes of one camera.
const GROUP_CACHE_SIZE = 240

/// A frame of a camera's tracks: the full and proxy tracks share locations.
export type Location = { group: bigint; object: bigint }
/// A group the media timeline lists: its first frame's wallclock in ms.
export type GroupRecord = { group: bigint; wallclock: number }

/// One camera broadcast: the groups its media timeline has listed since the
/// page connected, kept after the timeline drops them so the editor reaches
/// as far back as the relay's cache, and its proxy groups fetched so far.
export class Camera {
  readonly namespace: string[]
  /// Sorted by group id, which increases with wallclock.
  groups: GroupRecord[] = []
  private readonly known = new Set<bigint>()
  private readonly proxyGroups = new Map<bigint, Promise<Uint8Array[]>>()
  onTimeline: () => void = () => {}

  constructor(
    readonly session: MoqSession,
    readonly path: string,
    /// The camera's place in the editor's list, which numbers its key.
    public index: number
  ) {
    this.namespace = path.split('/')
  }

  get label(): string {
    return `CAM ${this.index + 1}`
  }

  /// Each timeline object lists the records of the groups still cached
  /// (draft-ietf-moq-msf-02 §7.1.1).
  async followTimeline(): Promise<void> {
    const subscription = await this.session.subscribeCurrentGroup(this.namespace, TIMELINE_TRACK)
    for await (const object of subscription) {
      const records = JSON.parse(new TextDecoder().decode(object.objectPayload)) as [number, [number, number], number][]
      let added = false
      for (const [, [group], wallclock] of records) {
        const id = BigInt(group)
        if (!this.known.has(id)) {
          this.known.add(id)
          this.groups.push({ group: id, wallclock })
          added = true
        }
      }
      if (added) {
        this.groups.sort((a, b) => (a.group < b.group ? -1 : 1))
        this.onTimeline()
      }
    }
  }

  get liveWallclock(): number | undefined {
    const last = this.groups.at(-1)
    return last && last.wallclock + 1000
  }

  wallclockOf(location: Location): number | undefined {
    const record = this.groups.find((record) => record.group === location.group)
    return record && record.wallclock + Number(location.object) * FRAME_MS
  }

  /// The frame shown at `wallclock`: the object of the last group started by
  /// then, counted in frames from its start.
  locationAt(wallclock: number): Location | undefined {
    let found: GroupRecord | undefined
    for (const record of this.groups) {
      if (record.wallclock > wallclock) {
        break
      }
      found = record
    }
    found ??= this.groups[0]
    if (!found) {
      return undefined
    }
    const object = Math.max(0, Math.floor((wallclock - found.wallclock) / FRAME_MS))
    return { group: found.group, object: BigInt(object) }
  }

  nextGroup(group: bigint): bigint | undefined {
    return this.groups.find((record) => record.group > group)?.group
  }

  previousGroup(group: bigint): bigint | undefined {
    return this.groups.findLast((record) => record.group < group)?.group
  }

  /// The proxy frames of a group, fetched once and kept for a while. The
  /// newest group may still be growing, so it is fetched each time.
  proxyGroup(group: bigint): Promise<Uint8Array[]> {
    if (group >= (this.groups.at(-1)?.group ?? 0n)) {
      return this.fetchGroup(PROXY_TRACK, group)
    }
    let frames = this.proxyGroups.get(group)
    if (!frames) {
      frames = this.fetchGroup(PROXY_TRACK, group)
      this.proxyGroups.set(group, frames)
      if (this.proxyGroups.size > GROUP_CACHE_SIZE) {
        this.proxyGroups.delete(this.proxyGroups.keys().next().value!)
      }
    }
    return frames
  }

  /// One frame of the full track.
  async fullFrame(location: Location): Promise<Uint8Array | undefined> {
    const fetched = await this.session.fetch(
      this.namespace,
      FULL_TRACK,
      { groupId: location.group, objectId: location.object },
      { groupId: location.group, objectId: location.object + 1n }
    )
    for await (const object of fetched) {
      return object.objectPayload
    }
    return undefined
  }

  private async fetchGroup(track: string, group: bigint): Promise<Uint8Array[]> {
    // An end object of 0 asks for the whole group (draft-14 §9.16).
    const fetched = await this.session.fetch(
      this.namespace,
      track,
      { groupId: group, objectId: 0n },
      { groupId: group, objectId: 0n }
    )
    const frames: Uint8Array[] = []
    for await (const object of fetched) {
      frames[Number(object.objectId)] = object.objectPayload
    }
    return frames
  }
}
