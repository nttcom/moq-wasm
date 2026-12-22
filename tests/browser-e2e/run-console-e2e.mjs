#!/usr/bin/env node

import { copyFileSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'

import {
  registerSignalHandlers,
  runCommand,
  runMain,
  spawnProcess,
  spawnViteServer,
  terminateAll,
  waitForOutput
} from './process.mjs'
import { ensureLinuxEnvironment, repoRoot, resolveCommandName } from '../../scripts/dev-env.mjs'
import { ensureRelayCertificates } from '../../scripts/ensure-relay-certs.mjs'
import {
  assertE2EPrerequisites,
  buildBinaries,
  findFreePort,
  getDefaultBaseUrl,
  getDefaultMoqtUrl,
  getDefaultWebPort,
  waitForHttpOk
} from './helpers.mjs'
import { nativeRelayEnv, startVts, vtsAppsFile, vtsVerifyUrl } from './vts-dev.mjs'

const consoleWebDir = resolve(repoRoot, 'services', 'console', 'web')
const publisherPath = '/moq-wasm/examples/media/publisher/index.html'
const childProcesses = []

async function main() {
  ensureLinuxEnvironment()
  await ensureRelayCertificates()
  const workDir = mkdtempSync(join(tmpdir(), 'console-e2e-'))
  const registryFile = join(workDir, 'registry.json')
  const projectsFile = join(workDir, 'projects.json')
  copyFileSync(resolve(repoRoot, vtsAppsFile), registryFile)

  const cleanup = async () => {
    await terminateAll(childProcesses)
    rmSync(workDir, { recursive: true, force: true })
  }
  registerSignalHandlers(cleanup)

  try {
    const npm = resolveCommandName('npm')
    await runCommand(npm, ['ci'], { cwd: repoRoot, env: process.env })
    await runCommand(npm, ['run', 'wasm', '-w', 'moq-wasm'], {
      cwd: repoRoot,
      env: process.env
    })
    await runCommand(npm, ['run', 'build', '-w', 'console-web'], {
      cwd: repoRoot,
      env: process.env
    })
    assertE2EPrerequisites()

    childProcesses.push(await startVts(registryFile))
    const [consoleBinary, relayBinary] = buildBinaries(['console', 'relay'])

    const moqtUrl = getDefaultMoqtUrl()
    const relay = spawnProcess('relay', relayBinary, [], {
      cwd: repoRoot,
      env: {
        ...process.env,
        ...nativeRelayEnv(),
        OTEL_SDK_DISABLED: 'true'
      }
    })
    childProcesses.push(relay)

    const webBaseUrl = getDefaultBaseUrl()
    const vite = spawnViteServer(getDefaultWebPort())
    childProcesses.push(vite)

    const consolePort = await findFreePort()
    const consoleUrl = `http://127.0.0.1:${consolePort}`
    childProcesses.push(
      spawnProcess('console', consoleBinary, [], {
        cwd: repoRoot,
        env: {
          ...process.env,
          PORT: String(consolePort),
          CONSOLE_DEV_SUB: 'e2e-employee',
          CONSOLE_DEV_EMAIL: 'e2e-employee@example.com',
          CONSOLE_REGISTRY_FILE: registryFile,
          CONSOLE_PROJECTS_FILE: projectsFile,
          CONSOLE_STATIC_DIR: join(consoleWebDir, 'dist'),
          CONSOLE_RELAY_URL: moqtUrl
        }
      })
    )
    await Promise.all([
      waitForOutput(relay, /Relay server started/, 'relay', 180_000),
      waitForHttpOk(`${webBaseUrl}${publisherPath}`, 120_000),
      waitForHttpOk(`${consoleUrl}/`, 300_000)
    ])

    await runCommand(
      resolveCommandName('npx'),
      ['playwright', 'test', '--config', 'tests/browser-e2e/playwright.console.config.ts'],
      {
        cwd: repoRoot,
        env: {
          ...process.env,
          CONSOLE_E2E_BASE_URL: consoleUrl,
          CONSOLE_E2E_VERIFY_URL: vtsVerifyUrl,
          CONSOLE_E2E_MOQT_URL: moqtUrl,
          CONSOLE_E2E_PUBLISHER_URL: `${webBaseUrl}${publisherPath}`
        }
      }
    )
  } finally {
    await cleanup()
  }
}

runMain(main)
