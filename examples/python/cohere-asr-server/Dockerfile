# vLLM's build for Cohere Transcribe 2, which the model card names.
FROM vllm/vllm-openai:cohere-asr-v2@sha256:e9017cae8e0c7ef40f68fe4dd811b355a327fb88bf5d0449b9e6d5f4b3480901

# Bake the weights into the image so a cold start does not wait for a download.
ARG COHERE_REVISION=faabecdb2427a8a7d2ea1715927cb8cf8caf4f25
RUN python3 -c "import sys; from huggingface_hub import snapshot_download; \
snapshot_download('CohereLabs/cohere-transcribe-2.0-vllm', revision=sys.argv[1], local_dir='/opt/cohere-transcribe-2')" \
        ${COHERE_REVISION} \
    && rm -rf /opt/cohere-transcribe-2/.cache
ENV HF_HUB_OFFLINE=1 VLLM_USE_V2_MODEL_RUNNER=1
EXPOSE 8080
# The transcriber sends the asr name as the model name, so the server serves it under that name.
ENTRYPOINT ["vllm", "serve", "/opt/cohere-transcribe-2", "--served-model-name", "cohere-transcribe-2", \
    "--trust-remote-code", "--host", "0.0.0.0", "--port", "8080", "--gpu-memory-utilization", "0.85"]
