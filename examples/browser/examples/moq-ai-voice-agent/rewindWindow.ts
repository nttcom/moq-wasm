export type ReplayWindow = { startSeconds: number; endSeconds: number; seekable: boolean }

export function replayWindow(seek: {
  replayableStartSeconds: number
  liveEdgeSeconds: number
  seekable: boolean
}): ReplayWindow {
  return { startSeconds: seek.replayableStartSeconds, endSeconds: seek.liveEdgeSeconds, seekable: seek.seekable }
}

/// The assistant turn is stamped when the bot starts speaking, after the first audio packet was
/// captured, so its first syllable can lie up to a couple of packets before `turn`.
export const TURN_PREROLL_SECONDS = 0.25

/// Whether the answer whose first record is stamped `turnMs` lies inside the player's replayable
/// window. Turns from before a reconnect or older than the publisher's cache are outside it. The
/// same offset as the pre-roll keeps the answer that just started replayable before the live edge's
/// newest group is recorded.
export function isTurnReplayable(turnMs: number, window: ReplayWindow | undefined): boolean {
  if (!window?.seekable || window.endSeconds <= window.startSeconds) {
    return false
  }
  const atSeconds = turnMs / 1000
  return atSeconds >= window.startSeconds && atSeconds <= window.endSeconds + TURN_PREROLL_SECONDS
}

/// The capture position to seek to for the answer stamped `turnMs`, with a small pre-roll so its
/// opening syllable is heard, clamped to the replayable window.
export function turnSeekSeconds(turnMs: number, window: ReplayWindow): number {
  return Math.max(window.startSeconds, turnMs / 1000 - TURN_PREROLL_SECONDS)
}

export type ScrubAxis = { min: number; max: number; disabled: boolean }

/// The scrubber spans absolute capture seconds of the replayable window, as the SDK's
/// `PlayerControls` seekbar does, so its value never depends on how far the live edge has moved.
export function scrubAxis(window: ReplayWindow | undefined): ScrubAxis {
  if (!window) {
    return { min: 0, max: 0, disabled: true }
  }
  return {
    min: window.startSeconds,
    max: window.endSeconds,
    disabled: !window.seekable || window.endSeconds <= window.startSeconds
  }
}

export type ScrubAction = { kind: 'live' } | { kind: 'seek'; captureSeconds: number }

/// A scrubber value at or past the right end goes live instead of seeking to a capture time the
/// live player would silently clamp.
export function scrubAction(valueSeconds: number, window: ReplayWindow): ScrubAction {
  if (!Number.isFinite(valueSeconds)) {
    return { kind: 'seek', captureSeconds: window.startSeconds }
  }
  if (valueSeconds >= window.endSeconds) {
    return { kind: 'live' }
  }
  return { kind: 'seek', captureSeconds: Math.max(window.startSeconds, valueSeconds) }
}

export function behindLiveSeconds(positionSeconds: number, window: ReplayWindow): number {
  return Math.max(0, window.endSeconds - positionSeconds)
}

/// Projects a capture time onto the replayable window, from its start (0) to the live edge (1).
export function projectCaptureSeconds(seconds: number, window: ReplayWindow): number {
  const span = window.endSeconds - window.startSeconds
  if (!(span > 0)) {
    return 1
  }
  return Math.min(1, Math.max(0, (seconds - window.startSeconds) / span))
}

export function formatBehind(seconds: number): string {
  return seconds < 0.05 ? '0.0 s' : `−${seconds.toFixed(1)} s`
}
