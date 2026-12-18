// Packs the package, installs the tarball in a new Vite project, and checks
// that tsc passes, the build emits the wasm, the five workers, the noise
// suppressor's wasm and the libopus encoder and decoder as files, and the packed
// THIRD_PARTY_NOTICES.md lists every bundled crate, C library and npm package.
// Run `npm run wasm` and `npm run build` first.
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { bundledCrates, bundledLibraries, bundledPackages } from './third-party-notices.mjs'

const packageDir = resolve(import.meta.dirname, '..')
const workspaceModules = resolve(packageDir, '../../node_modules')
const versionOf = (name) => JSON.parse(readFileSync(join(workspaceModules, name, 'package.json'), 'utf8')).version
const run = (command, args, cwd) => execFileSync(command, args, { cwd, stdio: 'inherit' })

const projectDir = mkdtempSync(join(tmpdir(), 'moq-wasm-consumer-'))
const [{ filename }] = JSON.parse(
  execFileSync('npm', ['pack', '--json', '--pack-destination', projectDir], { cwd: packageDir, encoding: 'utf8' })
)
writeFileSync(
  join(projectDir, 'package.json'),
  JSON.stringify({
    name: 'moq-wasm-consumer',
    private: true,
    type: 'module',
    dependencies: { 'moq-wasm': `file:./${filename}` },
    devDependencies: {
      '@types/dom-mediacapture-transform': versionOf('@types/dom-mediacapture-transform'),
      typescript: versionOf('typescript'),
      vite: versionOf('vite')
    }
  })
)
writeFileSync(
  join(projectDir, 'tsconfig.json'),
  JSON.stringify({
    compilerOptions: {
      target: 'esnext',
      module: 'esnext',
      moduleResolution: 'bundler',
      strict: true,
      noEmit: true,
      types: ['@types/dom-mediacapture-transform', 'vite/client'],
      lib: ['esnext', 'dom']
    },
    include: ['main.ts']
  })
)
writeFileSync(join(projectDir, 'index.html'), '<script type="module" src="./main.ts"></script>\n')
writeFileSync(
  join(projectDir, 'main.ts'),
  `import { MoqSession } from 'moq-wasm'
import { LivePlayer, createBroadcast, rnnoise } from 'moq-wasm/media'
import 'moq-wasm/media/player.css'
import 'moq-wasm/media/controls.css'
import { openRecording } from 'moq-wasm/recording'
import 'moq-wasm/element'

const session: MoqSession = await MoqSession.connect('https://relay.example:4433')
const broadcast = await createBroadcast(session, ['demo'])
await broadcast.addSource('microphone', { audio: true, audioProcessor: rnnoise })
console.log(LivePlayer)
const recording = await openRecording(session, 'https://recorder.example', 'app', 'id', { token: async () => 'jwt' })
await session.watchNamespaces(recording.prefix)
recording.close()
const player: HTMLElementTagNameMap['moq-player'] = document.createElement('moq-player')
player.token = async () => 'jwt'
`
)
run('npm', ['install', '--no-audit', '--no-fund'], projectDir)
run('npx', ['tsc'], projectDir)
run('npx', ['vite', 'build'], projectDir)

const assets = readdirSync(join(projectDir, 'dist', 'assets'))
const missing = [
  'moqt_bg',
  'videoEncoder',
  'audioEncoder',
  'dredAudioEncoder',
  'videoDecoder',
  'audioDecoder',
  'noise_suppressor',
  'opus_dred_encoder',
  'opus_dred_decoder'
].filter((part) => !assets.some((asset) => asset.includes(part)))
if (missing.length > 0) {
  console.error(`The consumer build lacks ${missing.join(', ')}; it has ${assets.join(', ')}`)
  process.exit(1)
}

const notices = readFileSync(join(projectDir, 'node_modules', 'moq-wasm', 'THIRD_PARTY_NOTICES.md'), 'utf8')
const unlisted = [...bundledCrates(), ...bundledLibraries(), ...(await bundledPackages())]
  .map(({ name, version }) => `${name} ${version}`)
  .filter((dependency) => !notices.includes(`\n## ${dependency}\n`))
if (unlisted.length > 0) {
  console.error(`The packed THIRD_PARTY_NOTICES.md lacks ${unlisted.join(', ')}; run npm run build`)
  process.exit(1)
}
console.log(
  `The consumer build in ${projectDir} has the wasm, the workers, the noise suppressor's wasm and the libopus encoder and decoder, and the notices list every bundled crate, C library and npm package.`
)
