const NAMED_CHANNEL_COUNTS = new Map([
  ['mono', 1],
  ['stereo', 2]
])

/// `mono`, `stereo`, a count such as `2` (the examples of msf-02), or `<n>ch`.
export function parseAudioChannelCount(channelConfig?: string): number | undefined {
  if (channelConfig === undefined) {
    return undefined
  }
  return NAMED_CHANNEL_COUNTS.get(channelConfig) ?? (Number(channelConfig.match(/^(\d+)(?:ch)?$/)?.[1]) || undefined)
}
