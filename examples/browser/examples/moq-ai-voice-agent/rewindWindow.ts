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

export type RulerTick = { fraction: number; label: string }

const RULER_CHAR_WIDTH = 6.6
const RULER_LABEL_GAP = 4

function formatRulerOffset(tenths: number): string {
  if (tenths === 0) {
    return '0 s'
  }
  const value = (Math.abs(tenths) / 10).toFixed(1).replace(/\.0$/, '')
  return `−${value} s`
}

/// Labels the shared time axis with offsets from the projected live edge. Endpoints align inward
/// and interior labels are dropped when rounding repeats a value or the text would overlap.
export function rulerTicks(window: ReplayWindow | undefined, plotWidth: number): RulerTick[] {
  if (!window || !(window.endSeconds - window.startSeconds > 0)) {
    return []
  }
  const span = window.endSeconds - window.startSeconds
  if (span < 0.1) {
    return [{ fraction: 1, label: '0 s' }]
  }
  const marks = plotWidth >= 330 ? 6 : plotWidth >= 160 ? 2 : 1
  const candidates: RulerTick[] = []
  for (let j = 0; j <= marks; j += 1) {
    const fraction = j / marks
    candidates.push({ fraction, label: formatRulerOffset(-Math.round(span * (1 - fraction) * 10)) })
  }
  const firstWidth = candidates[0].label.length * RULER_CHAR_WIDTH
  const lastWidth = candidates[marks].label.length * RULER_CHAR_WIDTH
  if (plotWidth < firstWidth + lastWidth + RULER_LABEL_GAP) {
    return [{ fraction: 1, label: '0 s' }]
  }
  const ticks: RulerTick[] = [candidates[0]]
  const values = new Set<number>([-Math.round(span * 10), 0])
  const lastStart = plotWidth - lastWidth
  let previousEnd = firstWidth
  for (let j = 1; j < marks; j += 1) {
    const tick = candidates[j]
    const tenths = -Math.round(span * (1 - tick.fraction) * 10)
    if (values.has(tenths)) {
      ticks.push({ fraction: tick.fraction, label: '' })
      continue
    }
    const width = tick.label.length * RULER_CHAR_WIDTH
    const center = tick.fraction * plotWidth
    const start = center - width / 2
    const end = center + width / 2
    if (start < previousEnd + RULER_LABEL_GAP || end > lastStart - RULER_LABEL_GAP) {
      ticks.push({ fraction: tick.fraction, label: '' })
      continue
    }
    values.add(tenths)
    ticks.push(tick)
    previousEnd = end
  }
  ticks.push(candidates[marks])
  return ticks
}
