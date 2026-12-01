// Records the V8 coverage of the SDK's modules on every Chromium page a Playwright worker opens, and in the
// page's Web Workers, when `MOQ_COVERAGE_DIR` is set. `scripts/coverage.mjs` reads the files it writes.
// Loaded by `examples/browser/playwright.config.ts`, which every Playwright worker evaluates.
import { mkdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { chromium } from '@playwright/test'

const SDK_SOURCE = '/sdk/js/js/src/'
/// A Web Worker's coverage can only be read while it runs, so it is read this often and on page close; what a
/// worker runs after the last read and before `terminate()` is not recorded.
const WORKER_READ_MS = 5000
const outDir = process.env.MOQ_COVERAGE_DIR

async function watchWorkers(page) {
  const cdp = await page.context().newCDPSession(page)
  const replies = new Map()
  const workers = new Map()
  const result = []
  let nextId = 1
  const send = (sessionId, method, params = {}) =>
    new Promise((resolve) => {
      const id = nextId++
      replies.set(id, resolve)
      cdp
        .send('Target.sendMessageToTarget', { sessionId, message: JSON.stringify({ id, method, params }) })
        .catch(() => replies.delete(id) && resolve(undefined))
    })
  cdp.on('Target.receivedMessageFromTarget', ({ sessionId, message }) => {
    const { id, result: reply, method, params } = JSON.parse(message)
    if (replies.has(id)) {
      replies.get(id)(reply)
      replies.delete(id)
    } else if (method === 'Debugger.scriptParsed' && params.url.includes(SDK_SOURCE)) {
      workers.get(sessionId)?.scripts.set(params.scriptId, undefined)
    }
  })
  cdp.on('Target.attachedToTarget', async ({ sessionId }) => {
    workers.set(sessionId, { scripts: new Map() })
    await send(sessionId, 'Profiler.enable')
    await send(sessionId, 'Debugger.enable')
    await send(sessionId, 'Profiler.startPreciseCoverage', { callCount: true, detailed: true })
    await send(sessionId, 'Runtime.runIfWaitingForDebugger')
  })
  cdp.on('Target.detachedFromTarget', ({ sessionId }) => workers.delete(sessionId))
  await cdp.send('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: true, flatten: false })

  const read = async () => {
    for (const [sessionId, { scripts }] of workers) {
      const coverage = await send(sessionId, 'Profiler.takePreciseCoverage')
      for (const { scriptId, url, functions } of coverage?.result ?? []) {
        if (!scripts.has(scriptId)) {
          continue
        }
        if (scripts.get(scriptId) === undefined) {
          scripts.set(scriptId, (await send(sessionId, 'Debugger.getScriptSource', { scriptId }))?.scriptSource)
        }
        result.push({ url, functions, source: scripts.get(scriptId) })
      }
    }
  }
  const timer = setInterval(() => void read(), WORKER_READ_MS)
  return async () => {
    clearInterval(timer)
    await read().catch(() => {})
    return result.filter((entry) => entry.source !== undefined)
  }
}

if (outDir) {
  mkdirSync(outDir, { recursive: true })
  const started = new Map()
  let written = 0

  const start = (page) => {
    const workerCoverage = watchWorkers(page).catch(() => async () => [])
    started.set(page, workerCoverage)
    page.coverage.startJSCoverage({ resetOnNavigation: false }).catch(() => {})
    // Coverage can only be read from an open page, so a page the spec closes itself is read first.
    const close = page.close.bind(page)
    page.close = async (options) => {
      await stop(page)
      return close(options)
    }
  }

  const stop = async (page) => {
    const workerCoverage = started.get(page)
    if (!workerCoverage) {
      return
    }
    started.delete(page)
    const workerResult = await (await workerCoverage)()
    const entries = await page.coverage.stopJSCoverage().catch(() => [])
    const result = [...entries.filter((entry) => entry.url.includes(SDK_SOURCE)), ...workerResult]
    writeFileSync(join(outDir, `browser-${process.pid}-${written++}.json`), JSON.stringify({ result }))
  }

  // A context a spec leaves open closes with its browser, which runs no context hook.
  const flushing = new WeakSet()
  const flushOnClose = (browser) => {
    if (!browser || flushing.has(browser)) {
      return
    }
    flushing.add(browser)
    const close = browser.close.bind(browser)
    browser.close = async (options) => {
      await Promise.all(browser.contexts().flatMap((context) => context.pages().map(stop)))
      return close(options)
    }
  }
  // The test runner's own hook for every context, so contexts a spec creates with `browser.newContext()` count.
  chromium._instrumentation.addListener({
    runAfterCreateBrowserContext: async (context) => {
      flushOnClose(context.browser())
      context.pages().forEach(start)
      context.on('page', start)
    },
    runBeforeCloseBrowserContext: async (context) => {
      await Promise.all(context.pages().map(stop))
    }
  })

  process.on('exit', () => {
    if (started.size > 0) {
      console.warn(`coverage: ${started.size} page(s) closed with their browser, not recorded`)
    }
  })
}
