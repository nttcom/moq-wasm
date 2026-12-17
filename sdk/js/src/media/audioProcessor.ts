/// The audio an `AudioProcessor` made from a track.
export type ProcessedAudio = {
  /// The track the SDK encodes in place of the input.
  track: MediaStreamTrack
  /// Stops processing and releases what the processor holds; the input track
  /// keeps running. The SDK calls it when the input is replaced or removed,
  /// the processor is switched, or the source closes.
  close(): void
}

/// Processes a source's audio before it is encoded, such as a noise
/// suppressor: `rnnoise`, or a library a page wraps in this shape. What it
/// rejects with is what `addSource`, `setAudio` or `setAudioProcessor`
/// rejects with.
export type AudioProcessor = (track: MediaStreamTrack) => Promise<ProcessedAudio>

/// Suppresses the background noise of the audio with RNNoise
/// (https://github.com/xiph/rnnoise) in an `AudioWorklet` at 48 kHz. It
/// removes steady noise such as fans and keyboards, not other voices. Its
/// wasm, about 400 KB (200 KB compressed), is fetched at the first call.
export const rnnoise: AudioProcessor = async (track) => (await import('./internal/rnnoise')).suppressNoise(track)
