export type SpliceStart = { groupId: bigint; aligned: boolean }

export type IncomingVerdict = {
  play: boolean
  start?: SpliceStart
}

export type OutgoingVerdict = 'play' | 'drop' | 'overrun'

export class RenditionSplice {
  private outgoingNewest: bigint | undefined
  private startGroupId: bigint | undefined
  incomingPlaying = false

  constructor(outgoingNewest: bigint | undefined) {
    this.outgoingNewest = outgoingNewest
  }

  get start(): bigint | undefined {
    return this.startGroupId
  }

  acceptOutgoing(groupId: bigint): OutgoingVerdict {
    if (this.startGroupId === undefined) {
      if (this.outgoingNewest === undefined || groupId > this.outgoingNewest) {
        this.outgoingNewest = groupId
      }
      return 'play'
    }
    if (groupId < this.startGroupId) {
      return 'play'
    }
    return groupId === this.startGroupId ? 'drop' : 'overrun'
  }

  acceptIncoming(groupId: bigint, objectId: bigint): IncomingVerdict {
    const verdict = this.judgeIncoming(groupId, objectId)
    this.incomingPlaying ||= verdict.play
    return verdict
  }

  private judgeIncoming(groupId: bigint, objectId: bigint): IncomingVerdict {
    if (this.startGroupId !== undefined) {
      return { play: groupId >= this.startGroupId }
    }
    if (objectId !== 0n) {
      return { play: false }
    }
    const newest = this.outgoingNewest
    const aligned = newest !== undefined && groupId >= newest && groupId <= newest + 1n
    const startGroupId = aligned ? newest + 1n : groupId
    this.startGroupId = startGroupId
    return {
      play: groupId >= startGroupId,
      start: { groupId: startGroupId, aligned }
    }
  }
}
