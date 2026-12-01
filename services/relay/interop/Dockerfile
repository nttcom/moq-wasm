# Relay image for moq-interop-runner. The runner mounts certificates at
# /certs/cert.pem and /certs/priv.key and passes the port in MOQT_PORT. Its
# healthcheck runs `sh`, so the runtime image needs a shell. Build from the
# repository root:
#   docker build -f services/relay/interop/Dockerfile -t moq-wasm-interop-relay .
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.0-slim-trixie@sha256:4d92a0744e1fc09016839c7658af38a00157c8d542a1684b32ce60f9a364fd31 AS chef
WORKDIR /workspace

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /workspace/recipe.json recipe.json
RUN cargo chef cook --release -p relay --recipe-path recipe.json
COPY . .
RUN cargo build --release -p relay

FROM debian:trixie-slim@sha256:a29215f6a35e51e22adffa17f89e9d2ef06214e64a2bad10d765c46aea49f11f
COPY --from=builder /workspace/target/release/relay /usr/local/bin/
COPY services/relay/interop/entrypoint.sh /usr/local/bin/
# The relay reads cert.pem and key.pem from RELAY_CERT_DIR; the runner names the key priv.key.
RUN mkdir /etc/relay-certs \
    && ln -s /certs/cert.pem /etc/relay-certs/cert.pem \
    && ln -s /certs/priv.key /etc/relay-certs/key.pem
ENV RELAY_CERT_DIR=/etc/relay-certs RELAY_AUTH_DISABLED=true
EXPOSE 4443/udp
USER 1000
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
