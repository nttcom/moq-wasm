const INTERVAL_MS = 1_000

export function createBitrateLogger(
  onReport: (kbps: number) => void,
  now: () => number = () => performance.now()
): (byteLength: number) => void {
  let bytesThisInterval = 0
  let lastLogTime = now()

  return (byteLength) => {
    bytesThisInterval += byteLength
    const time = now()
    const elapsedMs = time - lastLogTime
    if (elapsedMs >= INTERVAL_MS) {
      onReport((bytesThisInterval * 8) / elapsedMs)
      bytesThisInterval = 0
      lastLogTime = time
    }
  }
}
