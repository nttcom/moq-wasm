ARG RELAY_BUILD_PROFILE=debug
# source:   compile the relay inside the image (docker compose --profile build).
# prebuilt: take the relay binary from a build context holding only that binary
#           and services/relay/keys (CI builds it on the runner with cargo).
ARG RELAY_BINARY=source

FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.0-slim-trixie@sha256:4d92a0744e1fc09016839c7658af38a00157c8d542a1684b32ce60f9a364fd31 AS chef
# The build of jemalloc (tikv-jemalloc-sys) runs make.
RUN apt-get update && apt-get install -y --no-install-recommends make && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS source
ARG RELAY_BUILD_PROFILE

# Dependencies are cooked from the recipe alone so this layer is reused
# until a manifest or Cargo.lock changes; only the workspace crates are
# compiled after the source is copied in.
COPY --from=planner /workspace/recipe.json recipe.json
RUN case "$RELAY_BUILD_PROFILE" in \
      debug) cargo chef cook -p relay --recipe-path recipe.json ;; \
      release) cargo chef cook --profile dist -p relay --recipe-path recipe.json ;; \
      *) echo "unsupported RELAY_BUILD_PROFILE: $RELAY_BUILD_PROFILE" >&2; exit 1 ;; \
    esac

COPY . .
RUN case "$RELAY_BUILD_PROFILE" in \
      debug) cargo build -p relay && binary=target/debug/relay ;; \
      release) cargo build --profile dist -p relay && binary=target/dist/relay ;; \
      *) echo "unsupported RELAY_BUILD_PROFILE: $RELAY_BUILD_PROFILE" >&2; exit 1 ;; \
    esac && mkdir -p /out /workspace/services/relay/keys && cp "$binary" /out/relay

FROM scratch AS prebuilt
COPY relay /out/relay
COPY keys /workspace/services/relay/keys

FROM ${RELAY_BINARY} AS builder

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd

WORKDIR /app
COPY --from=builder /out/relay /usr/local/bin/relay
COPY --from=builder --chown=nonroot:nonroot /workspace/services/relay/keys /workspace/services/relay/keys
ENV RELAY_CERT_DIR=/workspace/services/relay/keys

EXPOSE 443/udp 444/udp
USER nonroot:nonroot
CMD ["/usr/local/bin/relay"]
