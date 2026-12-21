import { readFileSync } from 'node:fs'
import { registerHooks } from 'node:module'
import { fileURLToPath } from 'node:url'
import { defineConfig } from '@playwright/test'

// Emulates Vite's `?raw` and CSS imports for the unit tests, which run in Node without Vite.
registerHooks({
  load(url, context, nextLoad) {
    if (url.endsWith('.css')) {
      return { format: 'module', source: 'export default ""', shortCircuit: true }
    }
    if (!url.endsWith('?raw')) {
      return nextLoad(url, context)
    }
    const text = readFileSync(fileURLToPath(url), 'utf8')
    return { format: 'module', source: `export default ${JSON.stringify(text)}`, shortCircuit: true }
  }
})

// The `source` export condition resolves `moq-wasm` to its TypeScript sources,
// as the Vite build does, so unit tests need no built package or wasm module.
// The media entry point re-exports these names from the wasm package.
const WASM_STUB = `data:text/javascript,${encodeURIComponent(
  'export function parseCatalog(text) { return JSON.parse(text) }\n' +
    'export class Mp4Broadcast {}\n' +
    'export class KeyRing {\n' +
    '  static withSendKey() { return new KeyRing() }\n' +
    '  static receiveOnly() { return new KeyRing() }\n' +
    '  addKey() {}\n' +
    '  setSendKey() {}\n' +
    '  removeKey() {}\n' +
    '  rotationWatch() { return { async next() { return undefined }, close() {}, free() {} } }\n' +
    '}'
)}`

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === 'moq-wasm' || specifier.startsWith('moq-wasm/')) {
      return nextResolve(specifier, { ...context, conditions: ['source', ...(context.conditions ?? [])] })
    }
    if (specifier.endsWith('pkg/moqt')) {
      return { url: WASM_STUB, shortCircuit: true }
    }
    return nextResolve(specifier, context)
  }
})

export default defineConfig({
  testDir: '.',
  testMatch: /\.test\.ts$/,
  outputDir: './test-results/unit',
  reporter: 'list'
})
