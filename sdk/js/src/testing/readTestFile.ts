type NodeFs = { readFile(path: URL): Promise<Uint8Array<ArrayBuffer>> }

/// The bytes of a file next to the SDK sources. Unit tests run in Node, whose
/// `node:fs` the SDK's browser-only types do not declare.
export async function readTestFile(url: URL): Promise<Uint8Array<ArrayBuffer>> {
  const fs = (await import(/* @vite-ignore */ ['node', 'fs/promises'].join(':'))) as NodeFs
  return fs.readFile(url)
}
