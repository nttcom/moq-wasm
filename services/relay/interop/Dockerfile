# Relay image for moq-interop-runner. The runner mounts certificates at
# /certs/cert.pem and /certs/priv.key and passes the port in MOQT_PORT. Its
# healthcheck runs `sh`, so the runtime image needs a shell. Build from the
# repository root:
#   docker build -f services/relay/interop/Dockerfile -t moq-wasm-interop-relay .
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.0-slim-trixie@sha256:4d92a0744e1fc09016839c7658af38a00157c8d542a1684b32ce60f9a364fd31 AS chef
# The build of jemalloc (tikv-jemalloc-sys) runs make.
RUN apt-get update && apt-get install -y --no-install-recommends make && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /workspace/recipe.json recipe.json
RUN cargo chef cook --profile dist -p relay --recipe-path recipe.json
COPY . .
RUN cargo build --profile dist -p relay

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
COPY --from=builder /workspace/target/dist/relay /usr/local/bin/
COPY services/relay/interop/entrypoint.sh /usr/local/bin/
# The relay reads cert.pem and key.pem from RELAY_CERT_DIR; the runner names the key priv.key.
RUN mkdir /etc/relay-certs \
    && ln -s /certs/cert.pem /etc/relay-certs/cert.pem \
    && ln -s /certs/priv.key /etc/relay-certs/key.pem
ENV RELAY_CERT_DIR=/etc/relay-certs RELAY_AUTH_DISABLED=true
EXPOSE 4443/udp
USER 1000
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
