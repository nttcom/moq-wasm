// Line coverage of the SDK's TypeScript in `src`, from V8 coverage of the unit tests and the browser E2E.
//
//   NODE_V8_COVERAGE=<dir> npm test -w moq-wasm            the unit tests
//   MOQ_COVERAGE_DIR=<dir> node tests/browser-e2e/run-*.mjs  a browser E2E runner (scripts/coverage-browser.mjs)
//   node sdk/js/js/scripts/coverage.mjs <dir>...             merged coverage and uncovered lines per file
//
// A line counts when Vite's transform maps code to it, the transform the E2E pages run, so a file no run
// loads still counts its lines. It is covered when any run executed code mapped to it.
import { globSync, readdirSync, readFileSync } from 'node:fs'
import { relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { transformWithOxc } from 'vite'

const srcDir = resolve(fileURLToPath(import.meta.url), '../../src')
const BASE64 = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'

function isMeasured(path) {
  return (
    path.startsWith(`${srcDir}/`) &&
    path.endsWith('.ts') &&
    !path.endsWith('.d.ts') &&
    !path.endsWith('.test.ts') &&
    !path.includes('/testing/')
  )
}

/** Yields `[generatedLine, generatedColumn, sourceIndex, sourceLine]` for each mapped segment, 0-based. */
function* segments(mappings) {
  let sourceIndex = 0
  let sourceLine = 0
  let sourceColumn = 0
  for (const [generatedLine, line] of mappings.split(';').entries()) {
    let generatedColumn = 0
    for (const segment of line.split(',')) {
      const fields = []
      let value = 0
      let shift = 0
      for (const char of segment) {
        const digit = BASE64.indexOf(char)
        value += (digit & 31) << shift
        if (digit & 32) {
          shift += 5
        } else {
          fields.push(value & 1 ? -(value >>> 1) : value >>> 1)
          value = 0
          shift = 0
        }
      }
      if (fields.length === 0) {
        continue
      }
      generatedColumn += fields[0]
      if (fields.length >= 4) {
        sourceIndex += fields[1]
        sourceLine += fields[2]
        sourceColumn += fields[3]
        yield [generatedLine, generatedColumn, sourceIndex, sourceLine]
      }
    }
  }
}

function sourcePath(source, map, scriptUrl) {
  const url = new URL(`${map.sourceRoot ?? ''}${source}`, scriptUrl)
  if (url.protocol === 'file:') {
    return fileURLToPath(url)
  }
  const path = decodeURIComponent(url.pathname)
  const fsIndex = path.indexOf('/@fs/')
  return fsIndex >= 0 ? path.slice(fsIndex + '/@fs'.length) : path
}

/** Execution count at each character of a script: nested V8 ranges painted outermost first. */
function paintCounts(functions, length) {
  const counts = new Int32Array(length)
  const ranges = functions
    .flatMap((fn) => fn.ranges)
    .sort((a, b) => a.startOffset - b.startOffset || b.endOffset - a.endOffset)
  for (const { startOffset, endOffset, count } of ranges) {
    counts.fill(count, startOffset, Math.min(endOffset, length))
  }
  return counts
}

function lineStarts(lineLengths) {
  const starts = [0]
  for (const length of lineLengths) {
    starts.push(starts.at(-1) + length + 1)
  }
  return starts
}

function inlineSourceMap(source) {
  const match = /\/\/# sourceMappingURL=data:application\/json;(?:charset=utf-8;)?base64,([A-Za-z0-9+/=]+)\s*$/.exec(
    source
  )
  return match ? JSON.parse(Buffer.from(match[1], 'base64').toString('utf8')) : null
}

function* scripts(file) {
  const { result, 'source-map-cache': sourceMapCache = {} } = JSON.parse(readFileSync(file, 'utf8'))
  for (const { url, functions, source } of result) {
    if (!url.includes('/sdk/js/js/src/')) {
      continue
    }
    if (source !== undefined) {
      const map = inlineSourceMap(source)
      if (map) {
        yield { url, functions, map, lineLengths: source.split('\n').map((line) => line.length) }
      }
    } else if (sourceMapCache[url]) {
      const { data, lineLengths } = sourceMapCache[url]
      yield { url, functions, map: data, lineLengths }
    }
  }
}

function collectCovered(file, covered) {
  for (const { url, functions, map, lineLengths } of scripts(file)) {
    const starts = lineStarts(lineLengths)
    const counts = paintCounts(functions, starts.at(-1))
    const paths = map.sources.map((source) => sourcePath(source, map, url))
    for (const [generatedLine, generatedColumn, sourceIndex, sourceLine] of segments(map.mappings)) {
      const path = paths[sourceIndex]
      if (isMeasured(path) && counts[starts[generatedLine] + generatedColumn] > 0) {
        if (!covered.has(path)) {
          covered.set(path, new Set())
        }
        covered.get(path).add(sourceLine)
      }
    }
  }
}

async function executableLines(path) {
  const { map } = await transformWithOxc(readFileSync(path, 'utf8'), path, { sourcemap: true })
  return new Set([...segments(map.mappings)].map(([, , , sourceLine]) => sourceLine))
}

function percent(hit, total) {
  return total === 0 ? '-' : `${((100 * hit) / total).toFixed(1)}%`
}

const covered = new Map()
for (const dir of process.argv.slice(2)) {
  for (const name of readdirSync(dir).filter((name) => name.endsWith('.json'))) {
    collectCovered(resolve(dir, name), covered)
  }
}
const totals = { lines: 0, hit: 0 }
console.log('file\tlines\tcovered\tuncovered lines')
for (const path of globSync(`${srcDir}/**/*.ts`).filter(isMeasured).sort()) {
  const lines = await executableLines(path)
  const hits = covered.get(path) ?? new Set()
  const uncovered = [...lines].filter((line) => !hits.has(line)).sort((a, b) => a - b)
  const hit = lines.size - uncovered.length
  totals.lines += lines.size
  totals.hit += hit
  console.log(`${relative(srcDir, path)}\t${lines.size}\t${percent(hit, lines.size)}\t${ranges(uncovered)}`)
}
console.log(`total\t${totals.lines}\t${percent(totals.hit, totals.lines)}\t${totals.hit} covered`)

/** `[3, 4, 5, 9]` as `4-6,10`, 1-based. */
function ranges(lines) {
  const parts = []
  for (let i = 0; i < lines.length; i++) {
    let j = i
    while (j + 1 < lines.length && lines[j + 1] === lines[j] + 1) {
      j++
    }
    parts.push(i === j ? `${lines[i] + 1}` : `${lines[i] + 1}-${lines[j] + 1}`)
    i = j
  }
  return parts.join(',')
}
