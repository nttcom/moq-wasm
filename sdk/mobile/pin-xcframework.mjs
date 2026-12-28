// Points Package.swift's XCFramework at a released zip instead of the local build.
// The release workflow runs it for the commit of the `X.Y.Z` tag.
import { readFileSync, writeFileSync } from 'node:fs'

const [url, checksum] = process.argv.slice(2)
if (!url || !checksum) {
  console.error('usage: node sdk/mobile/pin-xcframework.mjs <url> <checksum>')
  process.exit(1)
}
const manifest = new URL('../../Package.swift', import.meta.url)
const local = 'path: "sdk/swift/build/MoqWasmFFI.xcframework"'
const parts = readFileSync(manifest, 'utf8').split(local)
if (parts.length !== 2) {
  console.error(`Package.swift must contain exactly once: ${local}`)
  process.exit(1)
}
writeFileSync(manifest, parts.join(`url: "${url}",\n            checksum: "${checksum}"`))
