// Decodes a packed sequence of HTJ2K frames and reports the time per frame.
let mod = null, variant = null;
function unpack(buf) {
  const v = new DataView(buf), frames = [];
  for (let o = 0; o < buf.byteLength; ) { const n = v.getUint32(o, true); frames.push(new Uint8Array(buf, o + 4, n)); o += 4 + n; }
  return frames;
}
self.onmessage = async ({ data }) => {
  if (!mod || variant !== data.variant) {
    const factory = (await import(`./decoder-${data.variant}.mjs`)).default;
    mod = await factory({ locateFile: () => `./decoder-${data.variant}.wasm` });
    variant = data.variant;
  }
  const frames = unpack(data.buf);
  const cap = 1920 * 1080 * 2, out = mod._malloc(cap), dims = mod._malloc(32);
  const inp = mod._malloc(4 * 1024 * 1024);
  const decode = (f) => { mod.HEAPU8.set(f, inp); const r = mod._decode_frame(inp, f.length, data.skip, out, cap, dims); if (r < 0) throw new Error("decode failed"); return r; };
  decode(frames[0]); // warm-up
  const times = [];
  const t0 = performance.now();
  for (let r = 0; r < data.rounds; r++) for (const f of frames) { const s = performance.now(); decode(f); times.push(performance.now() - s); }
  const total = performance.now() - t0;
  const d = Array.from(mod.HEAP32.subarray(dims >> 2, (dims >> 2) + 6));
  let image = null;
  if (data.wantImage) { const n = decode(frames[0]); image = mod.HEAPU8.slice(out, out + n); }
  times.sort((a, b) => a - b);
  self.postMessage({ mean: total / times.length, p95: times[Math.floor(times.length * 0.95)], dims: d, image, frames: times.length });
};
