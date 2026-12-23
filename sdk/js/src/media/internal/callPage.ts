export function callPage<T>(callback: () => T): T | undefined {
  try {
    return callback()
  } catch (error) {
    reportError(error)
    return undefined
  }
}

export function callEach<T>(listeners: Iterable<T>, call: (listener: T) => void): void {
  for (const listener of listeners) {
    callPage(() => call(listener))
  }
}
