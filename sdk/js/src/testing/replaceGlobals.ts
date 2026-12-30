/** Defines `fakes` on `globalThis`, and returns what puts the previous properties back. */
export function replaceGlobals(fakes: Record<string, unknown>): () => void {
  const originals = new Map<string, PropertyDescriptor | undefined>()
  for (const [name, value] of Object.entries(fakes)) {
    originals.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true })
  }
  return () => {
    for (const [name, descriptor] of originals) {
      if (descriptor) {
        Object.defineProperty(globalThis, name, descriptor)
      } else {
        Reflect.deleteProperty(globalThis, name)
      }
    }
  }
}
