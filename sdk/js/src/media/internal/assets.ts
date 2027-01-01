/// `load`, run at most once while it succeeds: a failure is forgotten, so the next call tries again.
export function loadOnce<T>(load: () => Promise<T>): () => Promise<T> {
  let loaded: Promise<T> | undefined
  return () =>
    (loaded ??= load().catch((error: unknown) => {
      loaded = undefined
      throw error
    }))
}

export async function fetchBytes(url: URL): Promise<ArrayBuffer> {
  const response = await fetch(url)
  if (!response.ok) {
    throw new Error(`${url.pathname.split('/').pop()}: HTTP ${response.status}`)
  }
  return response.arrayBuffer()
}

/// Goes through a Blob URL, not an asset: a consumer's bundler would inline the
/// small module as a data URL, or not emit it at all.
export async function addWorkletModule(context: AudioContext, source: string): Promise<void> {
  const url = URL.createObjectURL(new Blob([source], { type: 'text/javascript' }))
  try {
    await context.audioWorklet.addModule(url)
  } finally {
    URL.revokeObjectURL(url)
  }
}
