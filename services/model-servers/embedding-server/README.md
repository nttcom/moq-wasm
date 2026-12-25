# embedding-server

[llama.cpp](https://github.com/ggml-org/llama.cpp)'s CPU `llama-server` with [EmbeddingGemma 2](https://huggingface.co/ggml-org/embeddinggemma-2-GGUF) Q8_0 and its vision projector baked in, serving the OpenAI-compatible `/v1/embeddings` endpoint for recording search ([embeddinggemma.md](../../../docs/architecture/decisions/embeddinggemma.md)).

The image pins llama.cpp release `b13537` and model revision `6ea3e3a309d12a4779cfda98b8c19800d2d5da71` (`embeddinggemma-2-Q8_0.gguf`, 309,855,456 bytes; `mmproj-embeddinggemma-2-Q8_0.gguf`, 554,821,056 bytes) and checks both files' SHA-256 at build time. The GGUF carries mean pooling, the 768-dimensional output, and the dense projection, so the server needs no model-specific flags. It sets `--embeddings`, `-ub 2048`, and `-b 2048` because llama-server rejects inputs over 512 tokens by default while passages and queries can be longer.

The entrypoint adds `--mmproj /models/mmproj-embeddinggemma-2-Q8_0.gguf --image-max-tokens 70`, and the image sets `LLAMA_ARG_THREADS=1` (llama.cpp's `-t`). The thread count should not exceed the Cloud Run vCPU count: extra threads oversubscribe the instance (8 threads on 1 vCPU raised a 280-token image from 14.6 s to 37.2 s).

## Build and run

```shell
docker build -t embedding-server services/model-servers/embedding-server
docker run --rm -p 8080:8080 embedding-server
```

```shell
curl -sS http://localhost:8080/v1/embeddings \
  -H 'content-type: application/json' \
  -d '{"input": "こんにちは"}'
```

Image inputs use the OpenAI content array and take no prompt prefix:

```shell
printf '{"input":[{"content":[{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,%s"}}]}]}' "$(base64 < frame.jpg | tr -d '\n')" \
  | curl -sS http://localhost:8080/v1/embeddings -H 'content-type: application/json' -d @-
```

Images land in the same 768-dimensional space as text. llama-server can also fetch public `http(s)` media URLs; it refuses private addresses and `file://` by default, and the recorder sends `data:` URIs only.

The server listens on `${PORT:-8080}`, so it runs on Cloud Run CPU with `min-instances=0` and no extra arguments. The Cloud Run service needs an HTTP startup probe on `/health`: the port opens about 0.4 s after start, but the server answers 503 "Loading model" until the model is loaded (about 3.8 s measured). With the projector loaded, RSS is about 1.2 GB and the cgroup peak after one 70-token image is about 0.92 GB, so 1 vCPU / 2 GiB is enough. The Cloud Run service definition lives outside this repository.

## License

The model is Apache License 2.0 and llama.cpp is MIT; neither is vendored in this repository, and the model is downloaded at build time.
