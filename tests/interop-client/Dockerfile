# Test client image for moq-interop-runner. Build from the repository root:
#   docker build -f tests/interop-client/Dockerfile -t moq-wasm-interop-client .
FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.0-slim-trixie@sha256:4d92a0744e1fc09016839c7658af38a00157c8d542a1684b32ce60f9a364fd31 AS chef
WORKDIR /workspace

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /workspace/recipe.json recipe.json
RUN cargo chef cook --release -p interop-client --recipe-path recipe.json
COPY . .
RUN cargo build --release -p interop-client

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
COPY --from=builder /workspace/target/release/interop-client /usr/local/bin/
USER nonroot:nonroot
ENTRYPOINT ["/usr/local/bin/interop-client"]
