# EmbeddingGemma 2 on `llama-server` for Recording Search

**Status:** Accepted (2026-12-21)

## What

EmbeddingGemma 2 (Apache-2.0) served by the stock llama.cpp server (`llama-server --embeddings`), using the Q8_0 GGUF file `embeddinggemma-2-Q8_0.gguf` (309,855,456 bytes) from `ggml-org/embeddinggemma-2-GGUF`. `services/model-servers/embedding-server/` holds the image, which pins the llama.cpp server release and the model revision and bakes the model into the image. The server runs on Cloud Run CPU with `min-instances=0`; the Cloud Run service is defined outside this repository.

`recorder` calls the OpenAI-compatible `/v1/embeddings` endpoint with `reqwest` ([reqwest.md](reqwest.md)) and builds the query and document prompts that the model expects (`task: search result | query: {q}` and `title: {speaker} | text: {passage}`).

## Context

Natural-language search over recordings needs to embed Japanese transcripts and queries ([recorder/architecture.md](../recorder/architecture.md#recording-search-index)). The embedding server runs on Cloud Run CPU with no resident VM, so it must start quickly, use little memory, and need no GPU.

The prototype was measured on 2026-12-21 on aarch64 (Apple silicon, Lima VM); Cloud Run is x86:

- **Parity with the reference:** cosine similarity against sentence-transformers float32 over 20 Japanese sentences had a minimum of 0.99979 for Q8_0 and 0.99999 for BF16.
- **Recall:** R@5 was 1.00 on a hand-made corpus of 40 passages and 20 Japanese queries at both 768 and 256 dimensions. This is a small, easy corpus, not a benchmark.
- **Latency:** a single query took 58–70 ms p50 at 4 threads and 76–115 ms p50 at 2 threads.
- **Memory and startup:** peak RSS was about 650 MiB, and start to first embedding was 1.2–2.5 s with the model on local disk.
- **Quantization:** BF16 on CPU was about 16x slower than Q8_0, so Q8_0 is used. F16 is not used because the model card says float16 activations overflow.
- **Model metadata:** the GGUF carries mean pooling, a 768-dimensional output, and the dense projection, which llama.cpp applies itself, so the server needs no custom code.

## Alternatives

- **sentence-transformers Python server:** The reference implementation, but adds Python and PyTorch to the serving path, a large image, and another runtime to maintain. The server needs only tokenization, one forward pass, and pooling.
- **Text Embeddings Inference (TEI):** A Rust server with an OpenAI-compatible endpoint, but it has no confirmed support for EmbeddingGemma 2 at the time of this decision.
- **In-process ONNX through `ort`:** Adds `ort` and the ONNX Runtime to `recorder`, couples embedding memory to the API service, and requires an ONNX export plus reimplementing pooling and the dense projection. A separate server lets the embedding workload scale to zero on its own.
- **candle:** A Rust inference library, but there is no implementation of EmbeddingGemma 2 to use; writing the model and tokenizer from scratch is out of scope.
- **Managed embedding APIs:** Per-request cost and network latency, and recording transcripts leave the cluster for a third party. The self-hosted Q8_0 server matches the reference at the latency and memory above.
- **F16 or BF16 GGUF:** See Quantization above. BF16 also uses more memory.

## Decision

Serve EmbeddingGemma 2 Q8_0 with the stock llama.cpp `llama-server --embeddings` image, with the GGUF baked in at build time, on Cloud Run CPU.

Two settings must stay. `-ub 2048 -b 2048` is set because llama-server rejects inputs over 512 tokens by default, while passages and queries can be longer. `LLAMA_ARG_THREADS=1` is set because the thread count should not exceed the Cloud Run vCPU count.

The image also bakes `mmproj-embeddinggemma-2-Q8_0.gguf` (554,821,056 bytes), so `/v1/embeddings` embeds JPEG frames into the same 768-dimensional space as text; image inputs take no prompt prefix. The 70-token budget (`--image-max-tokens 70`) costs about 5.8x less CPU per frame than the default 280 and matched or beat it in retrieval (R@1 16/18 vs 14/18, R@5 18/18) on one film (147 frames, 18 queries); re-check on real recordings. Single frames are used instead of video clips: clips cost about 10x the latency, average away the timestamp, and need `--video-fps 1`. Frames are embedded directly instead of captioned by a VLM. Peak cgroup memory is about 1.0 GB after a 70-token image, so 1 vCPU / 2 GiB is enough.

## Consequences

- **Negative:** A request after scale-to-zero waits for the instance to start, the image to load, and the model to load (1.2–3.8 s from local disk; with the projector, about 0.3–0.5 s longer); Cloud Run cold start is not yet measured. CPU-only embedding of a large transcript backlog is slower than a GPU or BF16 batch run would be.
