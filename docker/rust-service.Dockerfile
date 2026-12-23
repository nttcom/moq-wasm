FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.0-slim-trixie@sha256:4d92a0744e1fc09016839c7658af38a00157c8d542a1684b32ce60f9a364fd31 AS chef
WORKDIR /workspace

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
ARG PACKAGE
# Dependencies are cooked from the recipe alone so this layer is reused
# until a manifest or Cargo.lock changes; only the workspace crates are
# compiled after the source is copied in.
COPY --from=planner /workspace/recipe.json recipe.json
RUN cargo chef cook --release -p ${PACKAGE} --recipe-path recipe.json
COPY . .
RUN cargo build --release -p ${PACKAGE}
# Exec-form CMD does not expand build args, so expose the package binary under
# a fixed link name for CMD to launch.
RUN mkdir /workspace/entrypoint && ln -s ${PACKAGE} /workspace/entrypoint/service

FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd
ARG PACKAGE
ARG PORT

WORKDIR /app
COPY --from=builder /workspace/target/release/${PACKAGE} /usr/local/bin/
COPY --from=builder /workspace/entrypoint/ /usr/local/bin/

EXPOSE ${PORT}
USER nonroot:nonroot
CMD ["/usr/local/bin/service"]
