import { defaultClientConditions, defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
import { globSync } from 'node:fs'
import { resolve } from 'node:path'

// Mirrors the mode utils/access.ts resolves, so the first paint already has the mode's colors: a module
// script runs only after it. utils/access.ts corrects it once resolved.
const ACCESS_MODE_BEFORE_PAINT = `{
  const query = new URLSearchParams(location.search)
  const hasToken = query.has('jwt') || new URLSearchParams(location.hash.slice(1)).has('jwt')
  const stored = localStorage.getItem('moqt.accessMode')
  const local = ['localhost', '127.0.0.1', '[::1]'].includes(location.hostname)
  document.documentElement.dataset.accessMode =
    hasToken ? 'temporary' : query.get('access') === 'public' ? 'public' : stored === 'temporary' || stored === 'public' ? stored : local ? 'public' : 'temporary'
}`

// Mirrors the language utils/i18n.ts reads from `<html lang>`. An English page stays hidden until its HTML
// is parsed and swapped to English, which happens before the page's module scripts run.
const LANG_BEFORE_PAINT = `{
  const stored = localStorage.getItem('moqt.lang')
  const lang = stored === 'ja' || stored === 'en' ? stored : navigator.language.startsWith('ja') ? 'ja' : 'en'
  const root = document.documentElement
  root.lang = lang
  if (lang === 'en') {
    root.style.visibility = 'hidden'
    const localize = (element) => {
      for (const { name, value } of Array.from(element.attributes)) {
        if (name === 'data-en') {
          const texts = Array.from(element.childNodes).filter((node) => node.nodeType === Node.TEXT_NODE && node.data.trim())
          if (texts.length === 0) {
            element.append(value)
          } else {
            texts[0].data = value
            texts.slice(1).forEach((node) => node.remove())
          }
        } else if (name.startsWith('data-en-')) {
          element.setAttribute(name.slice('data-en-'.length), value)
        }
      }
    }
    document.addEventListener('readystatechange', () => {
      if (document.readyState === 'interactive') {
        document.querySelectorAll('*').forEach(localize)
        root.style.visibility = ''
      }
    }, { once: true })
  }
}`

const beforePaint = {
  name: 'before-paint',
  transformIndexHtml: () => [
    { tag: 'script', children: ACCESS_MODE_BEFORE_PAINT, injectTo: 'head-prepend' },
    { tag: 'script', children: LANG_BEFORE_PAINT, injectTo: 'head-prepend' }
  ]
}

// Serves the browser E2E test pages and helper modules in tests/browser-e2e under
// `/moq-wasm/tests/` while the Vite root stays examples/browser.
const browserE2ETests = {
  name: 'browser-e2e-tests',
  configureServer(server) {
    const prefix = `${server.config.base}tests/`
    server.middlewares.use((request, _response, next) => {
      if (request.url) {
        const url = new URL(request.url, 'http://vite.local')
        if (url.pathname.startsWith(prefix)) {
          const path = url.pathname.slice(prefix.length)
          request.url = `${server.config.base}@fs${resolve(server.config.root, '../../tests/browser-e2e', path)}${url.search}`
        }
      }
      next()
    })
  }
}

export default defineConfig({
  base: '/moq-wasm/',
  plugins: [react(), beforePaint, browserE2ETests],
  resolve: {
    // The `source` export condition resolves `moq-wasm` to its TypeScript sources.
    conditions: ['source', ...defaultClientConditions]
  },
  server: {
    fs: {
      allow: ['..', '../..']
    }
  },
  build: {
    outDir: 'dist',
    rolldownOptions: {
      input: globSync('{index.html,examples/**/index.html}', { cwd: import.meta.dirname }).map((page) =>
        resolve(import.meta.dirname, page)
      )
    }
  }
})
