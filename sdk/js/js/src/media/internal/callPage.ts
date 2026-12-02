export function callPage<T>(callback: () => T): T | undefined {
  try {
    return callback()
  } catch (error) {
    reportError(error)
    return undefined
  }
}
