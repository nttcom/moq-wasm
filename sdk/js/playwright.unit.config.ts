import { readFileSync } from 'node:fs'
import { registerHooks } from 'node:module'
import { fileURLToPath } from 'node:url'
import { defineConfig } from '@playwright/test'

registerHooks({
  load(url, context, nextLoad) {
    if (!url.endsWith('?raw')) {
      return nextLoad(url, context)
    }
    const text = readFileSync(fileURLToPath(url), 'utf8')
    return { format: 'module', source: `export default ${JSON.stringify(text)}`, shortCircuit: true }
  }
})

// The wasm package is `--target web` ESM under a `package.json` without `type: module`, which Node
// refuses to require; a unit test that imports the player only needs the module to resolve and a
// valid catalog read as JSON, which is what the wasm parser returns for one.
const WASM_STUB = `data:text/javascript,${encodeURIComponent(`
export function parseCatalog(text) { return JSON.parse(text) }
export class KeyRing {
  static withSendKey() { return new KeyRing() }
  static receiveOnly() { return new KeyRing() }
  addKey() {}
  setSendKey() {}
  removeKey() {}
  rotationWatch() { return { async next() { return undefined }, close() {}, free() {} } }
}
`)}`

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.endsWith('pkg/moqt')) {
      return { url: WASM_STUB, shortCircuit: true }
    }
    return nextResolve(specifier, context)
  }
})

export default defineConfig({
  testDir: 'src',
  testMatch: /\.test\.ts$/,
  outputDir: './test-results/unit',
  reporter: 'list'
})
