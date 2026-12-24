// Appends the licenses of the crates built into moqt_bg.wasm and
// noise_suppressor.wasm, and of libopus in the opus_dred_*.wasm modules, to
// the Lucide notice in the built site.
// Run `npm run wasm` and `vite build` first.
import { readFileSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { bundledCrates, renderNotices } from '../../../sdk/js/scripts/third-party-notices.mjs'

const examplesDir = resolve(import.meta.dirname, '..')
const output = process.argv[2] ? resolve(process.argv[2]) : join(examplesDir, 'dist', 'THIRD_PARTY_NOTICES.md')
const lucide = readFileSync(join(examplesDir, 'public', 'THIRD_PARTY_NOTICES.md'), 'utf8').trimEnd()
writeFileSync(output, `${lucide}\n\n${renderNotices(bundledCrates())}\n`)
