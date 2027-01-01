// Writes THIRD_PARTY_NOTICES.md with the license and NOTICE files of every crate
// built into moqt_bg.wasm and noise_suppressor.wasm, of libopus in the
// opus_dred_*.wasm modules, and of every npm package Vite bundles into dist, the
// workers included, and with the notices of `third-party/`, for source adapted
// from other projects.
// Run `npm run wasm` first. check-pack.mjs imports the lists to check the
// packed notices, and sdk/gstreamer/third-party-notices.mjs lists its crates.
import { execFileSync } from 'node:child_process'
import { readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'

const packageDir = resolve(import.meta.dirname, '..')
const cargo = (args) =>
  execFileSync('cargo', args, {
    cwd: packageDir,
    encoding: 'utf8',
    maxBuffer: 64 * 1024 * 1024,
    stdio: ['ignore', 'pipe', 'inherit']
  })

// Registry crates in the normal dependencies of the workspace crates `roots`, with the
// features each build resolves, for `target` or else the host. Path crates are this
// repository's own.
export function linkedCrates(roots, target) {
  const listed = new Set(
    roots.flatMap((crate) =>
      cargo(['tree', '-p', crate, ...(target ? ['--target', target] : []), '-e', 'normal', '--prefix', 'none'])
        .split('\n')
        .filter(Boolean)
        .map((line) => line.split(' ').slice(0, 2).join(' '))
    )
  )
  // The metadata resolves the whole workspace, so it only locates the crates.
  const { packages } = JSON.parse(
    cargo(['metadata', '--format-version', '1', ...(target ? ['--filter-platform', target] : [])])
  )
  return packages
    .filter(({ name, version, source }) => source && listed.has(`${name} v${version}`))
    .map(({ name, version, license, authors, repository, manifest_path }) => ({
      name,
      version,
      license,
      authors,
      url: repository ?? `https://crates.io/crates/${name}`,
      dir: dirname(manifest_path)
    }))
}

export const bundledCrates = () => linkedCrates(['wasm', 'noise-suppressor'], 'wasm32-unknown-unknown')

// The C library opus/build.sh builds into the committed opus_dred_*.wasm.
export function bundledLibraries() {
  const version = readFileSync(join(packageDir, 'opus', 'build.sh'), 'utf8').match(/^OPUS_VERSION=(\S+)$/m)[1]
  return [
    { name: 'libopus', version, license: 'BSD-3-Clause', url: 'https://opus-codec.org', dir: join(packageDir, 'opus') }
  ]
}

// npm packages whose modules end up in a chunk of the SDK's own Vite build,
// built again in memory. Vite's `build.license` skips the worker bundles.
export async function bundledPackages() {
  const { build } = await import('vite')
  const dirs = new Set()
  const collect = {
    name: 'collect-bundled-packages',
    generateBundle(_options, bundle) {
      for (const output of Object.values(bundle)) {
        for (const id of output.type === 'chunk' ? output.moduleIds : []) {
          const at = id.lastIndexOf('/node_modules/')
          if (at >= 0) {
            const [first, second] = id.slice(at + '/node_modules/'.length).split('/')
            const name = first.startsWith('@') ? `${first}/${second}` : first
            dirs.add(join(id.slice(0, at), 'node_modules', name))
          }
        }
      }
    }
  }
  await build({
    root: packageDir,
    logLevel: 'warn',
    build: { write: false },
    plugins: [collect],
    worker: { plugins: () => [collect] }
  })
  return [...dirs].map((dir) => {
    const { name, version, license } = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'))
    return { name, version, license, url: `https://www.npmjs.com/package/${name}`, dir }
  })
}

// The license each `AND` term needs, taking MIT, else Apache-2.0, where a term offers a choice.
function chosenLicenses(expression) {
  return expression.split(' AND ').map((term) => {
    const choices = term.replace(/[()]/g, '').split(/ OR |\//)
    const preferred = ['MIT', 'Apache-2.0'].find((license) => choices.includes(license))
    if (preferred) {
      return preferred
    }
    if (choices.length === 1) {
      return choices[0]
    }
    throw new Error(`${expression} offers neither MIT nor Apache-2.0`)
  })
}

const readText = (path) => readFileSync(path, 'utf8').replaceAll('\r\n', '\n').trim()

const ownLicense = readFileSync(join(packageDir, 'LICENSE'), 'utf8')
const mitPermission = ownLicense.slice(ownLicense.indexOf('Permission is hereby granted'))

// The text of each license `chosenLicenses` picks: the file named after it
// (LICENSE-MIT), else the package's only LICENSE or COPYING.
function licenseTexts({ name, license, authors, dir }) {
  const files = readdirSync(dir).filter((file) => /^(licen[cs]e|copying)/i.test(file))
  // Some crates publish no license file; MIT then names their authors.
  if (files.length === 0 && authors?.length && chosenLicenses(license).join() === 'MIT') {
    return [`Copyright (c) ${authors.join(', ')}\n\n${mitPermission}`.trim()]
  }
  const unnamed = files.filter((file) => /^(licen[cs]e|copying)(\.(md|txt))?$/i.test(file))
  const texts = chosenLicenses(license).map((chosen) => {
    const family = chosen.split(/[-.]/)[0].toLowerCase()
    const file =
      files.find((file) => file.toLowerCase().split(/[-_.]/)[1] === family) ??
      (unnamed.length === 1 ? unnamed[0] : undefined)
    if (!file) {
      throw new Error(`${name} has no ${chosen} text among ${files.join(', ')}`)
    }
    const text = readText(join(dir, file))
    if (chosen !== 'MIT' || text.includes('Permission is hereby granted')) {
      return text
    }
    // A text that offers MIT without its permission notice, such as anymap3's COPYING.
    const copyright = text.split('\n').filter((line) => line.startsWith('Copyright'))
    if (copyright.length === 0) {
      throw new Error(`${name}'s ${file} names no copyright holder`)
    }
    return `${copyright.join('\n')}\n\n${mitPermission}`.trim()
  })
  // A crate may keep the licenses of all its terms in one file, as aws-lc-sys does.
  return [...new Set(texts)]
}

// Apache-2.0 §4(d) has a distribution reproduce a package's NOTICE.
const noticeTexts = ({ dir }) =>
  readdirSync(dir, { withFileTypes: true })
    .filter((file) => file.isFile() && /^notice/i.test(file.name))
    .map((file) => readText(join(dir, file.name)))

const fenced = (text) => `\`\`\`text\n${text}\n\`\`\``

const entry = (dependency) =>
  [
    `## ${dependency.name} ${dependency.version}`,
    `${dependency.url} (${dependency.license})`,
    ...[...licenseTexts(dependency), ...noticeTexts(dependency)].map(fenced)
  ].join('\n\n')

const byName = (a, b) =>
  a.name.localeCompare(b.name) || a.version.localeCompare(b.version, undefined, { numeric: true })

function adaptedSources() {
  const dir = join(packageDir, 'third-party')
  return readdirSync(dir).map((file) => `## ${file.replace(/\.txt$/, '')}\n\n${fenced(readText(join(dir, file)))}`)
}

// One section per dependency, by name and version.
export const renderEntries = (dependencies) => [...dependencies].sort(byName).map(entry).join('\n\n')

export function renderNotices(crates, packages = []) {
  const bundles = packages.length > 0 ? ', and dist bundles the following npm packages' : ''
  const sections = [
    renderEntries(crates),
    ...bundledLibraries().map(entry),
    renderEntries(packages),
    ...adaptedSources()
  ]
  return `\`moqt_bg.wasm\` and \`noise_suppressor.wasm\` are built from the following crates, \`opus_dred_encoder.wasm\` and \`opus_dred_decoder.wasm\` from libopus${bundles}. A crate or package offered under several licenses is used under the MIT License.

${sections.filter(Boolean).join('\n\n')}`
}

if (process.argv[1] === import.meta.filename) {
  writeFileSync(
    join(packageDir, 'THIRD_PARTY_NOTICES.md'),
    `# Third-party notices\n\n${renderNotices(bundledCrates(), await bundledPackages())}\n`
  )
}
