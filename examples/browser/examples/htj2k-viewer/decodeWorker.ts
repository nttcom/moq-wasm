// Decodes HTJ2K codestreams with the OpenJPH WebAssembly build and returns
// each frame as an ImageBitmap.

type Decoder = {
  HEAPU8: Uint8Array
  HEAP32: Int32Array
  _malloc(size: number): number
  _decode_frame(data: number, size: number, skipRes: number, out: number, capacity: number, dims: number): number
}

const OUTPUT_CAPACITY = 1920 * 1080 * 2
const INPUT_CAPACITY = 8 * 1024 * 1024

/// Built by `examples/htj2k-bench/scripts/build-wasm.sh` and copied into `public/htj2k/`.
const decoderBase = `${import.meta.env.BASE_URL}htj2k/`
const decoder: Promise<Decoder> = import(/* @vite-ignore */ `${decoderBase}decoder-simd.mjs`).then((module) =>
  module.default({ locateFile: () => `${decoderBase}decoder-simd.wasm` })
)

let buffers: { input: number; output: number; dims: number } | undefined

self.onmessage = async (event: MessageEvent<{ payload: ArrayBuffer }>) => {
  const module = await decoder
  buffers ??= {
    input: module._malloc(INPUT_CAPACITY),
    output: module._malloc(OUTPUT_CAPACITY),
    dims: module._malloc(32)
  }
  const payload = new Uint8Array(event.data.payload)
  const started = performance.now()
  module.HEAPU8.set(payload, buffers.input)
  const length = module._decode_frame(buffers.input, payload.length, 0, buffers.output, OUTPUT_CAPACITY, buffers.dims)
  if (length < 0) {
    self.postMessage({ error: 'decode failed' })
    return
  }
  const [width, height, chromaWidth] = module.HEAP32.subarray(buffers.dims >> 2, (buffers.dims >> 2) + 3)
  const planes = module.HEAPU8.subarray(buffers.output, buffers.output + length)
  const image = new ImageData(width, height)
  const rgba = image.data
  const cbStart = width * height
  const crStart = cbStart + chromaWidth * height
  for (let y = 0; y < height; y++) {
    for (let x = 0; x < width; x++) {
      const luma = planes[y * width + x]
      const chroma = y * chromaWidth + (x >> 1)
      const cb = planes[cbStart + chroma] - 128
      const cr = planes[crStart + chroma] - 128
      const index = (y * width + x) * 4
      rgba[index] = luma + 1.5748 * cr
      rgba[index + 1] = luma - 0.1873 * cb - 0.4681 * cr
      rgba[index + 2] = luma + 1.8556 * cb
      rgba[index + 3] = 255
    }
  }
  const bitmap = await createImageBitmap(image)
  self.postMessage({ bitmap, decodeMs: performance.now() - started }, { transfer: [bitmap] })
}
