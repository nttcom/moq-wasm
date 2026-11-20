# HTJ2K benchmark

Measures whether HTJ2K (JPEG 2000 Part 15) is usable for browser-based live
highlight editing over MoQT: how fast the browser decodes it in WebAssembly,
and how many bits the full-quality and proxy tracks need.

## Run

Requires [OpenJPH](https://github.com/aous72/OpenJPH) (`ojph_compress`,
`ojph_expand`; `brew install openjph`), Emscripten (`brew install emscripten`),
ffmpeg and Python 3.

```sh
scripts/build-wasm.sh          # web/decoder-{simd,scalar}.{mjs,wasm}
scripts/prepare-media.sh       # web/data/*.bin; --no-camera skips the local camera
python3 -m http.server 8731 --bind 127.0.0.1 --directory web
```

Open <http://127.0.0.1:8731/> in Chrome. The page decodes every sequence in a
Worker, with and without WASM SIMD, then decodes in 1, 2, 4 and 8 Workers at
once, and shows the first frame of each case.

To measure bitrate, PSNR and the size of each resolution prefix of a sequence:

```sh
python3 scripts/measure.py media/crowd.yuv 1920 1080 30 30 0.016 0.032
```

## Sequences

| Name | Source | Encoding |
| --- | --- | --- |
| `crowd_full` | Xiph `crowd_run_1080p50`, first 30 frames | 1920x1080 4:2:2 8-bit, qstep 0.016 |
| `crowd_proxy` | the same frames scaled to 480x270 | qstep 0.12 |
| `cam_full` / `cam_proxy` | 30 frames of a local webcam | as above |

Every codestream uses RPCL progression, 5 decomposition levels, one tile-part
per resolution (`-tileparts R`) and a TLM marker, so the first tile-parts of a
frame are a valid codestream for a lower resolution.

## Results (M1 Pro, Chrome, 2026-11-20)

Decode time per frame in one Worker:

| Case | Output | SIMD | Scalar |
| --- | --- | --- | --- |
| `crowd_full` | 1920x1080 | 25.4 ms | 46.6 ms |
| `crowd_full`, 1 level skipped | 960x540 | 7.3 ms | 13.4 ms |
| `crowd_full`, 2 levels skipped | 480x270 | 1.9 ms | 3.6 ms |
| `crowd_full`, 3 levels skipped | 240x135 | 0.6 ms | 1.0 ms |
| `crowd_proxy` | 480x270 | 1.4 ms | 2.4 ms |
| `crowd_proxy`, 1 level skipped | 240x135 | 0.5 ms | 0.8 ms |

Aggregate throughput with SIMD scales with the Workers: `crowd_full` 40, 154
and 260 frames/s with 1, 4 and 8 Workers; `crowd_proxy` 753, 2831 and 5227.

Bits for `crowd_run` at 30 frames/s:

| Stream | Mbps | PSNR |
| --- | --- | --- |
| Full, qstep 0.016 | 200 | 43.9 dB |
| Full, 480x270 prefix | 35 | (finer than a proxy needs) |
| Full, 240x135 prefix | 12 | |
| 480x270 encoded on its own, qstep 0.12 | 3.0 | 30.1 dB |
| H.264 480x270, all-intra, crf 23 | 3.6 | 30.9 dB |
| H.264 480x270, GOP 30, crf 28 | 0.8 | 30.5 dB |

The proxy PSNRs are against the 480x270 area-scaled frames. The webcam scene
was mostly static: its full stream took 24 Mbps and its proxy 0.3 Mbps.

## Findings

- Decoding is not the bottleneck: one Worker plays the full 1080p stream at
  30 frames/s, and a proxy costs about 1 ms per frame.
- A resolution prefix of the full stream is too large to be the proxy: the
  low-resolution subbands are quantized as finely as the full image, and HTJ2K
  has no quality layers to drop. A proxy encoded on its own from the scaled
  frame costs about as much as all-intra H.264, about 4 times GOP-based H.264.
- The proxy's own resolution prefix still gives the multiview thumbnails.
