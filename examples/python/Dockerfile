FROM ghcr.io/astral-sh/uv:0.14.0@sha256:63f073253f2826c7776cfd6072c08003422c4ada0ed87c7edc734ad2358f2c7f AS uv

# The moq-wasm SDK (sdk/python) builds into an abi3 wheel for Python 3.11+, so the Debian
# python3 that runs maturin here need not be 3.11.
FROM rust:1.100.0-slim-trixie@sha256:6f14b2b4b278ec0d50aa1d69541c304ce0f95e0f6268487aa9924af1c2e9aebe AS moq-wasm-wheel
COPY --from=uv /uv /usr/local/bin/uv
RUN apt-get update && apt-get install -y --no-install-recommends python3 && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY . .
RUN UV_PYTHON_DOWNLOADS=never uv build --wheel --python python3 --out-dir /wheels sdk/python

# What every bot image starts from: Python, uv, the workspace's manifests and the moq-wasm wheel.
FROM python:3.11-slim-trixie@sha256:0dd364ba7e10242f07755449e3a3d0e35f9efd987952737b90def6709ab0c5ce AS bot-base
COPY --from=uv /uv /usr/local/bin/uv
ENV UV_COMPILE_BYTECODE=1 UV_LINK_MODE=copy UV_PYTHON_DOWNLOADS=never
RUN apt-get update && apt-get upgrade -y && rm -rf /var/lib/apt/lists/*
RUN pip uninstall -y setuptools
# The bots decode what strangers send, so every final stage runs as this user.
RUN useradd --system --uid 65532 --no-create-home nonroot

# The bots keep their repository depth so the lock's ../../sdk/python path resolves; the /app
# symlink keeps /app as the path the services run.
WORKDIR /workspace/examples/python
RUN ln -s /workspace/examples/python /app
# Copy only what the bots need: a developer's checkout keeps an untracked .env next to them.
COPY examples/python/pyproject.toml examples/python/uv.lock ./
COPY examples/python/moq-bot-job/pyproject.toml moq-bot-job/
COPY examples/python/moq-system-one-bot/pyproject.toml moq-system-one-bot/
COPY examples/python/moq-chat-moderation/pyproject.toml moq-chat-moderation/
COPY examples/python/moq-camera-detection/pyproject.toml moq-camera-detection/
COPY examples/python/moq-ptz-tracking/pyproject.toml moq-ptz-tracking/
COPY examples/python/moq-meeting-transcriber/pyproject.toml moq-meeting-transcriber/
COPY examples/python/moq-ai-voice-agent/pyproject.toml moq-ai-voice-agent/
COPY --from=moq-wasm-wheel /wheels /wheels

# `bots`: every bot without the transcriber's models.
FROM bot-base AS bots
# This stage has no sdk/python for the lock's path source, so uv skips moq-wasm and the prebuilt
# wheel is installed instead.
RUN uv sync --frozen --no-dev --all-packages --no-install-workspace --no-install-package moq-wasm \
    && uv pip install --no-deps /wheels/moq_wasm-*.whl
COPY examples/python/moq-bot-job/moq_bot_job moq-bot-job/moq_bot_job
COPY examples/python/moq-system-one-bot/moq_system_one_bot moq-system-one-bot/moq_system_one_bot
COPY examples/python/moq-chat-moderation/moq_chat_moderation moq-chat-moderation/moq_chat_moderation
COPY examples/python/moq-camera-detection/moq_camera_detection moq-camera-detection/moq_camera_detection
COPY examples/python/moq-ptz-tracking/moq_ptz_tracking moq-ptz-tracking/moq_ptz_tracking
COPY examples/python/moq-meeting-transcriber/moq_meeting_transcriber moq-meeting-transcriber/moq_meeting_transcriber
COPY examples/python/moq-ai-voice-agent/moq_ai_voice_agent moq-ai-voice-agent/moq_ai_voice_agent
# The bot service starts each bot as `python -m <package>.bot` from any directory. --inexact keeps
# the moq-wasm wheel installed above, which an exact sync would remove.
RUN uv sync --frozen --no-dev --all-packages --inexact --no-install-package moq-wasm
# Deployed bot types may run /app/<bot>/.venv/bin/python.
RUN for bot in moq-chat-moderation moq-camera-detection moq-ptz-tracking moq-meeting-transcriber moq-ai-voice-agent; do \
        ln -s ../.venv $bot/.venv || exit 1; \
    done
# The user has no home; libraries write their caches under $HOME.
ENV HOME=/tmp
USER nonroot:nonroot

# `voice-agent`: the voice agent alone. Its speech-to-text, LLM and text-to-speech run in the cloud, so it
# leaves out the other bots' dependencies and the transcriber's models, and starts from a much smaller pull.
FROM bot-base AS voice-agent
RUN uv sync --frozen --no-dev --package moq-ai-voice-agent --no-install-workspace --no-install-package moq-wasm \
    && uv pip install --no-deps /wheels/moq_wasm-*.whl
COPY examples/python/moq-bot-job/moq_bot_job moq-bot-job/moq_bot_job
COPY examples/python/moq-system-one-bot/moq_system_one_bot moq-system-one-bot/moq_system_one_bot
COPY examples/python/moq-ai-voice-agent/moq_ai_voice_agent moq-ai-voice-agent/moq_ai_voice_agent
RUN uv sync --frozen --no-dev --package moq-ai-voice-agent --inexact --no-install-package moq-wasm \
    && ln -s ../.venv moq-ai-voice-agent/.venv
# The Cloud Run service runs one bot per held HTTP request. The GKE Job passes its own args,
# which override this CMD.
ENV PATH="/app/.venv/bin:$PATH"
# The user has no home; libraries write their caches under $HOME.
ENV HOME=/tmp
USER nonroot:nonroot
CMD ["python", "-m", "moq_bot_job.serve", "moq_ai_voice_agent.bot"]

FROM rust:1.100.0-slim-trixie@sha256:6f14b2b4b278ec0d50aa1d69541c304ce0f95e0f6268487aa9924af1c2e9aebe AS bot-dispatcher
WORKDIR /workspace
COPY . .
RUN cargo build --locked --release -p bot-dispatcher

# `demo`: the bots with the bot service, which launches them as local processes (compose.demo.yml).
FROM bots AS demo
COPY --from=bot-dispatcher /workspace/target/release/bot-dispatcher /usr/local/bin/
CMD ["/usr/local/bin/bot-dispatcher"]

FROM bots

# Bake the transcriber's CPU models into the image so a new room does not wait for a download. The
# bot's user owns them: huggingface_hub writes to its cache when a model's repository has changed.
ENV HF_HOME=/opt/huggingface
USER root
RUN install --directory --owner nonroot --group nonroot "$HF_HOME"
USER nonroot:nonroot
RUN .venv/bin/python -c \
    "from faster_whisper import download_model; from moq_meeting_transcriber.bot import DEFAULT_MODEL; download_model(DEFAULT_MODEL)" \
    && .venv/bin/python -c \
    "from huggingface_hub import snapshot_download; from moq_meeting_transcriber.granite import MODEL; snapshot_download(MODEL)" \
    && .venv/bin/python -c \
    "from huggingface_hub import snapshot_download; from moq_meeting_transcriber.cohere import MODEL; snapshot_download(MODEL, allow_patterns=['*.json', '*.jinja', 'model.safetensors'])" \
    && .venv/bin/python -c \
    "from huggingface_hub import snapshot_download; from moq_meeting_transcriber.kanaria import FILES, MODEL, REVISION; snapshot_download(MODEL, revision=REVISION, allow_patterns=FILES)" \
    && .venv/bin/python -c \
    "from moq_meeting_transcriber.haas_ternary import download_haas_ternary; download_haas_ternary()"
