# The browser examples built as deploy.yml builds them for GitHub Pages, under /moq-wasm/.
FROM node:22.23.5-trixie-slim@sha256:f0960f8dc047f358e3fb428f36ccba21732194fa5f0cac849f401e63e62fb9e6 AS node

FROM rust:1.100.0-slim-trixie@sha256:6f14b2b4b278ec0d50aa1d69541c304ce0f95e0f6268487aa9924af1c2e9aebe AS wasm
ARG TARGETARCH
COPY --from=node /usr/local/bin/node /usr/local/bin/node
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates && rm -rf /var/lib/apt/lists/*
RUN case "$TARGETARCH" in \
      amd64) target=x86_64-unknown-linux-musl; sha256=c09f971ecaed9a2efc80fdcea7a00ef6b53c7fadc8c57d1f61b53a6aa66b668a ;; \
      arm64) target=aarch64-unknown-linux-musl; sha256=e17ef0806381c3a0acb9c9ddad643a49facaa5a2ecf657a421d4d8f3357a24b7 ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && curl -fsSL -o /tmp/wasm-pack.tar.gz \
      "https://github.com/wasm-bindgen/wasm-pack/releases/download/v0.15.0/wasm-pack-v0.15.0-${target}.tar.gz" \
    && echo "${sha256}  /tmp/wasm-pack.tar.gz" | sha256sum -c - \
    && tar -xzf /tmp/wasm-pack.tar.gz --strip-components=1 -C /usr/local/bin "wasm-pack-v0.15.0-${target}/wasm-pack" \
    && rm /tmp/wasm-pack.tar.gz \
    && rustup target add wasm32-unknown-unknown
WORKDIR /workspace
COPY . .
RUN wasm-pack build sdk/js --target web --out-name moqt --out-dir=pkg \
    && node examples/browser/scripts/third-party-notices.mjs /tmp/THIRD_PARTY_NOTICES.md

FROM node:22.23.5-trixie-slim@sha256:f0960f8dc047f358e3fb428f36ccba21732194fa5f0cac849f401e63e62fb9e6 AS web
WORKDIR /workspace
COPY . .
RUN npm ci
COPY --from=wasm /workspace/sdk/js/pkg sdk/js/pkg
COPY --from=wasm /tmp/THIRD_PARTY_NOTICES.md examples/browser/public/THIRD_PARTY_NOTICES.md
RUN cd examples/browser && npx vite build

FROM nginx:1.31-alpine@sha256:25a0ee122bb000ec1286aa01f6dd34c8e01fb1a2c730e723398c513093cdc2c8
COPY --from=web /workspace/examples/browser/dist /usr/share/nginx/html/moq-wasm
