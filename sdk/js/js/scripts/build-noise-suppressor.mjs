// Builds crates/noise-suppressor for wasm32 and copies the module to
// pkg/noise_suppressor.wasm, where src/media/internal/rnnoise.ts loads it.
// `npm run wasm` deletes it before wasm-pack, which runs wasm-opt on every .wasm
// in pkg/: this stripped module has no target_features section, so wasm-opt
// would reject its bulk memory instructions.
import { execFileSync } from 'node:child_process'
import { copyFileSync } from 'node:fs'
import { resolve } from 'node:path'

const packageDir = resolve(import.meta.dirname, '..')
const messages = execFileSync(
  'cargo',
  [
    'build',
    '-p',
    'noise-suppressor',
    '--lib',
    '--target',
    'wasm32-unknown-unknown',
    '--release',
    '--message-format=json-render-diagnostics',
    // The workspace's release profile is shared with the services; size wins here.
    '--config',
    'profile.release.lto=true',
    '--config',
    'profile.release.codegen-units=1',
    '--config',
    'profile.release.opt-level="s"',
    '--config',
    'profile.release.strip=true'
  ],
  { cwd: packageDir, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }
)
const wasm = messages
  .split('\n')
  .filter((line) => line.startsWith('{'))
  .map((line) => JSON.parse(line))
  .find(({ reason, target }) => reason === 'compiler-artifact' && target?.name === 'noise_suppressor')
  ?.filenames.find((name) => name.endsWith('.wasm'))
if (!wasm) {
  throw new Error('cargo built no noise_suppressor.wasm')
}
copyFileSync(wasm, resolve(packageDir, 'pkg/noise_suppressor.wasm'))
