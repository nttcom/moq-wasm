# llama.cpp's CPU server, pinned to release b13537 (linux/amd64, linux/arm64).
FROM ghcr.io/ggml-org/llama.cpp:server-b13537@sha256:ab99642c0973d2fd4ba23b8ebfd3431b68f3008fcb2ba0273ef26958828b7131

# Bake the weights into the image so a cold start does not wait for a download.
ARG EMBEDDINGGEMMA_REVISION=6ea3e3a309d12a4779cfda98b8c19800d2d5da71
ARG EMBEDDINGGEMMA_SHA256=2188ac1deca4b77dffefd603c2776a9d76d9d74ec01841392982ebb840b09135
ARG MMPROJ_SHA256=0531309472a6bc6f4b146c3736eee7795ec9db1903c25490d3c937490cef6dd8
RUN mkdir -p /models \
    && curl -fsSL -o /models/embeddinggemma-2-Q8_0.gguf \
        "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/${EMBEDDINGGEMMA_REVISION}/embeddinggemma-2-Q8_0.gguf" \
    && echo "${EMBEDDINGGEMMA_SHA256}  /models/embeddinggemma-2-Q8_0.gguf" | sha256sum -c - \
    && curl -fsSL -o /models/mmproj-embeddinggemma-2-Q8_0.gguf \
        "https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/${EMBEDDINGGEMMA_REVISION}/mmproj-embeddinggemma-2-Q8_0.gguf" \
    && echo "${MMPROJ_SHA256}  /models/mmproj-embeddinggemma-2-Q8_0.gguf" | sha256sum -c -

EXPOSE 8080
ENV LLAMA_ARG_THREADS=1
# Cloud Run sets PORT; local runs default to 8080.
ENTRYPOINT ["sh", "-c", "exec /app/llama-server --embeddings -ub 2048 -b 2048 -m /models/embeddinggemma-2-Q8_0.gguf --mmproj /models/mmproj-embeddinggemma-2-Q8_0.gguf --image-max-tokens 70 --host 0.0.0.0 --port ${PORT:-8080}"]
