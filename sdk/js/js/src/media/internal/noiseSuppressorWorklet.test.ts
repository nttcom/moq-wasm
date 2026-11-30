import { expect, test } from '@playwright/test'

type Processor = { process: (inputs: Float32Array[][], outputs: Float32Array[][]) => boolean }

const QUANTUM_FRAMES = 128
/// Where the fake module keeps its samples.
const ADDRESS = 64

/// Stands in for crates/noise-suppressor: its "denoised" sample is the input
/// sample plus 0.5, and every call grows (replaces) the memory, which
/// detaches the views made before as `memory.grow` does.
class FakeInstance {
  readonly exports = {
    memory: { buffer: new ArrayBuffer(ADDRESS + QUANTUM_FRAMES * 4) },
    samples: () => ADDRESS,
    process: (length: number) => {
      const grown = this.exports.memory.buffer.slice(0)
      this.exports.memory.buffer = grown
      const samples = new Float32Array(grown, ADDRESS, length)
      samples.set(samples.map((sample) => sample + 0.5))
    }
  }
}

const scope = globalThis as Record<string, unknown>
let registered: (new (options: { processorOptions: { wasm: ArrayBuffer } }) => Processor) | undefined
scope.AudioWorkletProcessor = class {}
scope.registerProcessor = (_name: string, processor: typeof registered) => {
  registered = processor
}
const loaded = import('./noiseSuppressorWorklet.js')
const originalWebAssembly = globalThis.WebAssembly

test.beforeEach(() => {
  scope.WebAssembly = { Module: class {}, Instance: FakeInstance }
})

test.afterEach(() => {
  scope.WebAssembly = originalWebAssembly
})

test('each channel goes through its own instance, read back after the memory grows', async () => {
  // Arrange
  await loaded
  const processor = new registered!({ processorOptions: { wasm: new ArrayBuffer(0) } })
  const quantum = (first: number) => Float32Array.from({ length: QUANTUM_FRAMES }, (_, index) => first + index / 1000)
  const outputs = [new Float32Array(QUANTUM_FRAMES), new Float32Array(QUANTUM_FRAMES)]

  // Act: two quanta, so the second reads through a grown memory
  processor.process([[quantum(0), quantum(1)]], [outputs])
  processor.process([[quantum(2), quantum(3)]], [outputs])

  // Assert
  expect([...outputs[0]]).toEqual([...quantum(2)].map((sample) => Math.fround(Math.fround(sample) + 0.5)))
  expect([...outputs[1]]).toEqual([...quantum(3)].map((sample) => Math.fround(Math.fround(sample) + 0.5)))
})
