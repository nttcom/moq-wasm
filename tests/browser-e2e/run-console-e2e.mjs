#!/usr/bin/env node

import { copyFileSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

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
import { recorderBotType, recorderServeArgs } from './recorder-dev.mjs'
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
    const [consoleBinary, relayBinary, recorderBinary, botDispatcherBinary] = buildBinaries([
      'console',
      'relay',
      'recorder',
      'bot-dispatcher'
    ])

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
    const recorderPort = await findFreePort()
    const recorderUrl = `http://127.0.0.1:${recorderPort}`
    const recorderBotPort = await findFreePort()
    const storeUrl = `${pathToFileURL(join(workDir, 'recordings')).href}/`
    const dispatcherPort = await findFreePort()
    const dispatcherUrl = `http://127.0.0.1:${dispatcherPort}`
    const botTypes = JSON.stringify({
      recorder: recorderBotType({
        recorderBinary,
        recorderUrl: `http://127.0.0.1:${recorderBotPort}`,
        relayUrl: moqtUrl,
        storeUrl,
        workDir: join(workDir, 'recorder-work')
      })
    })
    childProcesses.push(
      spawnProcess(
        'recorder-serve',
        recorderBinary,
        recorderServeArgs({
          listen: `127.0.0.1:${recorderPort}`,
          botListen: `127.0.0.1:${recorderBotPort}`,
          allowedOrigin: consoleUrl,
          relayUrl: moqtUrl,
          storeUrl,
          workDir: join(workDir, 'recorder-work')
        }),
        {
          cwd: repoRoot,
          env: {
            ...process.env,
            AUTH_VTS_URL: vtsVerifyUrl
          }
        }
      )
    )
    childProcesses.push(
      spawnProcess('bot-dispatcher', botDispatcherBinary, [], {
        cwd: repoRoot,
        env: {
          ...process.env,
          PORT: String(dispatcherPort),
          BOT_DISPATCHER_PUBLIC_URL: dispatcherUrl,
          BOT_DISPATCHER_TYPES: botTypes,
          BOT_DISPATCHER_STORE_URL: `${pathToFileURL(join(workDir, 'bot-dispatcher')).href}/`,
          BOT_DISPATCHER_VTS_URL: vtsVerifyUrl,
          BOT_DISPATCHER_REGISTRY_FILE: registryFile
        }
      })
    )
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
          CONSOLE_RELAY_URL: moqtUrl,
          CONSOLE_RECORDER_URL: recorderUrl
        }
      })
    )
    await Promise.all([
      waitForOutput(relay, /Relay server started/, 'relay', 180_000),
      waitForHttpOk(`${webBaseUrl}${publisherPath}`, 120_000),
      waitForHttpOk(`${recorderUrl}/healthz`, 60_000),
      waitForHttpOk(`${dispatcherUrl}/healthz`, 60_000),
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
          CONSOLE_E2E_PUBLISHER_URL: `${webBaseUrl}${publisherPath}`,
          CONSOLE_E2E_BOT_DISPATCHER_URL: dispatcherUrl
        }
      }
    )
  } finally {
    await cleanup()
  }
}

runMain(main)
