import type { RecordedEvent } from '../recordedEvents'

const CAPTION_US = 4_000_000

/// What `PlaybackGroup.shownEvents` returns: `events` for a chat or
/// transcript list, `captions` keyed by speaker.
export type ShownRecordedEvents = {
  readonly events: readonly RecordedEvent[]
  readonly captions: ReadonlyMap<string, RecordedEvent>
}

export function shownRecordedEvents(
  events: readonly RecordedEvent[],
  positionMicros: number | undefined
): ShownRecordedEvents {
  if (positionMicros === undefined) {
    return { events: [], captions: new Map() }
  }
  const shown = events.filter((event) => event.atMicros <= positionMicros).sort((a, b) => a.atMicros - b.atMicros)
  const captions = new Map<string, RecordedEvent>()
  for (const event of shown) {
    if (event.kind === 'transcript' && positionMicros - event.atMicros < CAPTION_US) {
      captions.set(event.speaker, event)
    }
  }
  return { events: shown, captions }
}
