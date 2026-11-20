// Decodes HTJ2K codestreams with the OpenJPH WebAssembly build and returns
// each frame as an ImageBitmap. `skip` leaves out that many of the finest
// resolutions, each halving the picture.

type Decoder = {
  HEAPU8: Uint8Array
  HEAP32: Int32Array
  _malloc(size: number): number
  _decode_frame(data: number, size: number, skipRes: number, out: number, capacity: number, dims: number): number
}

export type DecodeRequest = { id: number; payload: ArrayBuffer; skip: number }
export type DecodeResponse = { id: number; bitmap?: ImageBitmap; decodeMs: number }

const OUTPUT_CAPACITY = 1920 * 1080 * 2
const INPUT_CAPACITY = 8 * 1024 * 1024

/// Built by `examples/htj2k-bench/scripts/build-wasm.sh` and copied into `public/htj2k/`.
const decoderBase = `${import.meta.env.BASE_URL}htj2k/`
const decoder: Promise<Decoder> = import(/* @vite-ignore */ `${decoderBase}decoder-simd.mjs`).then((module) =>
  module.default({ locateFile: () => `${decoderBase}decoder-simd.wasm` })
)

let buffers: { input: number; output: number; dims: number } | undefined

self.onmessage = async (event: MessageEvent<DecodeRequest>) => {
  const { id, payload, skip } = event.data
  const module = await decoder
  buffers ??= {
    input: module._malloc(INPUT_CAPACITY),
    output: module._malloc(OUTPUT_CAPACITY),
    dims: module._malloc(32)
  }
  const bytes = new Uint8Array(payload)
  const started = performance.now()
  module.HEAPU8.set(bytes, buffers.input)
  const length = module._decode_frame(buffers.input, bytes.length, skip, buffers.output, OUTPUT_CAPACITY, buffers.dims)
  if (length < 0) {
    self.postMessage({ id, decodeMs: 0 } satisfies DecodeResponse)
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
      const luma = 1.164 * (planes[y * width + x] - 16)
      const chroma = y * chromaWidth + (x >> 1)
      const cb = planes[cbStart + chroma] - 128
      const cr = planes[crStart + chroma] - 128
      const index = (y * width + x) * 4
      rgba[index] = luma + 1.793 * cr
      rgba[index + 1] = luma - 0.213 * cb - 0.533 * cr
      rgba[index + 2] = luma + 2.112 * cb
      rgba[index + 3] = 255
    }
  }
  const bitmap = await createImageBitmap(image)
  self.postMessage({ id, bitmap, decodeMs: performance.now() - started } satisfies DecodeResponse, {
    transfer: [bitmap]
  })
}
