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
/// suppressor; a page wraps a library in this shape. What it rejects with is
/// what `addSource`, `setAudio` or `setAudioProcessor` rejects with.
export type AudioProcessor = (track: MediaStreamTrack) => Promise<ProcessedAudio>

