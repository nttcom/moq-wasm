# embedding-server

[llama.cpp](https://github.com/ggml-org/llama.cpp)'s CPU `llama-server` with [EmbeddingGemma 2](https://huggingface.co/ggml-org/embeddinggemma-2-GGUF) Q8_0 baked in, serving the OpenAI-compatible `/v1/embeddings` endpoint for recording search ([embeddinggemma.md](../../docs/architecture/decisions/embeddinggemma.md)).

The image pins llama.cpp release `b13537` and model revision `6ea3e3a309d12a4779cfda98b8c19800d2d5da71` (`embeddinggemma-2-Q8_0.gguf`, 309,855,456 bytes) and checks the file's SHA-256 at build time. The GGUF carries mean pooling, the 768-dimensional output, and the dense projection, so the server needs no extra flags beyond `--embeddings`, `-ub 2048`, and `-b 2048`. llama-server rejects inputs over 512 tokens by default, while passages and queries can be longer, so the larger batch sizes are required.

## Build and run

```shell
docker build -t embedding-server deploy/embedding-server
docker run --rm -p 8080:8080 embedding-server
```

```shell
curl -sS http://localhost:8080/v1/embeddings \
  -H 'content-type: application/json' \
  -d '{"input": "こんにちは"}'
```

The server listens on `${PORT:-8080}`, so it runs on Cloud Run CPU with `min-instances=0` and no extra arguments. The Cloud Run service needs an HTTP startup probe on `/health`: the port opens about 0.4 s after start, but the server answers 503 "Loading model" until the model is loaded (about 3.8 s measured). The Cloud Run service definition lives outside this repository.

## License

The model is Apache License 2.0 and llama.cpp is MIT; neither is vendored in this repository, and the model is downloaded at build time.
