import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { registerHooks } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { defineConfig } from '@playwright/test'

const stubs = mkdtempSync(join(tmpdir(), 'browser-examples-unit-'))
process.on('exit', () => rmSync(stubs, { recursive: true, force: true }))

function stub(name: string, source: string): string {
  const path = join(stubs, name)
  writeFileSync(path, source)
  return pathToFileURL(path).href
}

const STUBS: Record<string, string> = {
  'moq-wasm': stub(
    'moq-wasm.cjs',
    `exports.RequestError = class RequestError extends Error {
  reasonPhrase = ''
}`
  ),
  'moq-wasm/media': stub(
    'media.cjs',
    `exports.RemoteBroadcast = class RemoteBroadcast {}
exports.extractCatalogTracks = () => []
exports.parseCatalog = (text) => JSON.parse(text)`
  ),
  '../../../utils/page': stub(
    'page.cjs',
    `exports.getErrorMessage = (error) => (error instanceof Error ? error.message : String(error))`
  ),
  '../../../utils/i18n': stub('i18n.cjs', `exports.t = (_ja, en) => en`)
}

registerHooks({
  resolve(specifier, context, nextResolve) {
    const source = STUBS[specifier]
    const viewer = context.parentURL?.endsWith('/examples/live-translate/viewer/translationPlayer.ts')
    const languages = context.parentURL?.endsWith('/examples/live-translate/viewer/languages.ts')
    if (source !== undefined && (viewer || (languages && specifier.endsWith('/i18n')))) {
      return { url: source, shortCircuit: true }
    }
    return nextResolve(specifier, context)
  }
})

export default defineConfig({
  testDir: '.',
  testIgnore: ['tests/**'],
  testMatch: /\.test\.ts$/,
  outputDir: './test-results/unit',
  reporter: 'list'
})
