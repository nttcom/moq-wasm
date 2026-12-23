/// How long a microphone stays quiet before its frames are held back, as
/// libopus waits before DTX. It carries the end of a word.
const HANGOVER_MICROS = 200_000
/// How often the silence is repeated, as in libopus's DTX. It is well within
/// the second a player keeps following the sound's position, and tells a
/// listener that joins, or lost the last one, that the microphone is silent.
const SILENCE_INTERVAL_MICROS = 400_000

export type GatedFrame<Frame> = { kind: 'audio' | 'silence'; frame: Frame }

type State<Frame> =
  | { talking: true; quietMicros: number }
  | {
      talking: false
      /// The newest frame, not sent before the one after it tells whether it
      /// leads into speech.
      held: { frame: Frame; durationMicros: number }
      sinceSilenceMicros: number
    }

/// Which encoded frames of a microphone to send. Every frame is encoded, so
/// the encoder's timeline has no holes; while the microphone is silent, a
/// `silence` goes out in place of one frame every 400 ms and the others are
/// dropped. When the sound resumes, the frame before it goes first, since the
/// start of a word can be too soft to be scored as speech.
export class SilenceGate<Frame> {
  private state: State<Frame> = { talking: true, quietMicros: 0 }

  /// Takes the next frame and returns what to send now, in order.
  push(frame: Frame, durationMicros: number, active: boolean): GatedFrame<Frame>[] {
    const state = this.state
    if (state.talking) {
      const quietMicros = active ? 0 : state.quietMicros + durationMicros
      if (quietMicros <= HANGOVER_MICROS) {
        this.state = { talking: true, quietMicros }
        return [{ kind: 'audio', frame }]
      }
      this.state = { talking: false, held: { frame, durationMicros }, sinceSilenceMicros: SILENCE_INTERVAL_MICROS }
      return []
    }
    const { held, sinceSilenceMicros } = state
    if (active) {
      this.state = { talking: true, quietMicros: 0 }
      return [
        { kind: 'audio', frame: held.frame },
        { kind: 'audio', frame }
      ]
    }
    const due = sinceSilenceMicros >= SILENCE_INTERVAL_MICROS
    this.state = {
      talking: false,
      held: { frame, durationMicros },
      sinceSilenceMicros: (due ? 0 : sinceSilenceMicros) + held.durationMicros
    }
    return due ? [{ kind: 'silence', frame: held.frame }] : []
  }
}
