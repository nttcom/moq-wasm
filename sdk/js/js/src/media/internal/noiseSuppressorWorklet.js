// An AudioWorklet module that rnnoise.ts imports as raw text, so it stays
// plain JS without imports.

/// One wasm instance per channel: crates/noise-suppressor keeps its RNNoise
/// state in a static.
class Channel {
  constructor(module) {
    this.exports = new WebAssembly.Instance(module, {}).exports
    this.address = this.exports.samples()
  }

  /// Made per call: `memory.grow` detaches the views made before.
  view(length) {
    return new Float32Array(this.exports.memory.buffer, this.address, length)
  }

  /// Writes `input` denoised, 10 ms behind, into `output`.
  process(input, output) {
    this.view(input.length).set(input)
    this.exports.process(input.length)
    output.set(this.view(output.length))
  }
}

/// Denoises each input channel with RNNoise; `processorOptions.wasm` holds
/// the bytes of crates/noise-suppressor.
class NoiseSuppressor extends AudioWorkletProcessor {
  constructor({ processorOptions }) {
    super()
    this.module = new WebAssembly.Module(processorOptions.wasm)
    this.channels = []
  }

  process(inputs, outputs) {
    const input = inputs[0]
    const output = outputs[0]
    for (let channel = 0; channel < Math.min(input.length, output.length); channel++) {
      this.channels[channel] ??= new Channel(this.module)
      this.channels[channel].process(input[channel], output[channel])
    }
    return true
  }
}

registerProcessor('noise-suppressor', NoiseSuppressor)
