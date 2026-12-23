import type { ReviewClock } from './reviewClock'

/// Capture-time range a member can replay. While live, `endMicros` is the
/// boundary where a seek goes live.
export type PlayableRange = { startMicros: number; endMicros: number; live: boolean }

export type GroupMember = {
  readonly audioContext: AudioContext | undefined
  range(): PlayableRange | undefined
  /// The media timeline could not be received, so `range()` stays undefined;
  /// false while it is still loading and on a live player.
  rangeFailed(): boolean
  livePositionMicros(): number | undefined
  join(link: GroupLink): void
  leave(positionMicros: number | undefined): void
  goLive(keepPaused: boolean): void
  skipBackFromLiveMicros(targetMicros: number): number
  align(positionMicros: number): void
  hold(positionMicros: number): void
  setPaused(paused: boolean): void
}

export type GroupLink = {
  readonly clock: ReviewClock
  seek(captureMicros: number): void
  skip(seconds: number): void
  goLive(): void
  setPaused(paused: boolean): void
  placeAgain(): void
  leave(): void
}

const members = new WeakMap<object, GroupMember>()

export function registerGroupMember(player: object, member: GroupMember): void {
  members.set(player, member)
}

export function groupMemberOf(player: object): GroupMember {
  const member = members.get(player)
  if (!member) {
    throw new Error('not a LivePlayer')
  }
  return member
}
