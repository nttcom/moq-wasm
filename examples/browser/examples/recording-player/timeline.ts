import type { TimelineEvent } from 'moq-wasm/media'

/// How long a transcribed utterance stays on its speaker's tile.
const CAPTION_US = 4_000_000

export function captionAt(events: TimelineEvent[], speaker: string, at: number): TimelineEvent | undefined {
  return events.findLast(
    (event) => event.kind === 'transcript' && event.speaker === speaker && event.at <= at && at - event.at < CAPTION_US
  )
}
