# syntax=docker/dockerfile:1

# Rust toolchain shared by the application builder.
FROM rust:1.100.1-trixie AS rust-toolchain
ARG SCCACHE_VERSION=0.17.0
ARG SCCACHE_SHA256=67c4a96dd237c1f518f6b36083f270f9976d516f1e57fce891755ea782e50006
RUN apt-get update && apt-get install -y \
    ca-certificates \
    cmake \
    curl \
    pkg-config \
    build-essential \
  && rm -rf /var/lib/apt/lists/*
RUN curl --fail --location \
      --output /tmp/sccache.tar.gz \
      "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl.tar.gz" \
    && printf '%s  %s\n' "${SCCACHE_SHA256}" /tmp/sccache.tar.gz | sha256sum --check \
    && tar --extract \
      --gzip \
      --file /tmp/sccache.tar.gz \
      --strip-components 1 \
      --directory /usr/local/bin \
      "sccache-v${SCCACHE_VERSION}-x86_64-unknown-linux-musl/sccache" \
    && rm /tmp/sccache.tar.gz

# Server build stage
FROM rust-toolchain AS builder
ENV SYSTEM_DEPS_LIBHEIF_LINK=static
COPY scripts/install-libheif.sh /tmp/install-libheif.sh
RUN bash /tmp/install-libheif.sh
WORKDIR /usr/src/redseat-daemon

# Cache this whole layer for unchanged manifests; sccache reuses unaffected crates
# when a manifest change requires Cargo to rebuild the layer.
# The placeholder build is cleaned with `cargo clean -p`, not by path: where Cargo
# keeps its artifacts and fingerprints depends on its version (build-dir layout).
COPY Cargo.toml Cargo.lock build.rs ./
COPY crates/redseat-daemon/Cargo.toml crates/redseat-daemon/Cargo.toml
COPY crates/redseat-direct/Cargo.toml crates/redseat-direct/Cargo.toml
COPY crates/redseat-embedding/Cargo.toml crates/redseat-embedding/Cargo.toml
COPY crates/redseat-gallery-dl/Cargo.toml crates/redseat-gallery-dl/Cargo.toml
COPY crates/redseat-log/Cargo.toml crates/redseat-log/Cargo.toml
COPY crates/redseat-onnx/Cargo.toml crates/redseat-onnx/Cargo.toml
COPY crates/redseat-process/Cargo.toml crates/redseat-process/Cargo.toml
COPY crates/redseat-recognition/Cargo.toml crates/redseat-recognition/Cargo.toml
COPY crates/redseat-tagging/Cargo.toml crates/redseat-tagging/Cargo.toml
COPY crates/redseat-video/Cargo.toml crates/redseat-video/Cargo.toml
COPY crates/redseat-webrtc/Cargo.toml crates/redseat-webrtc/Cargo.toml
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=secret,id=sccache_gha_token \
    --mount=type=secret,id=sccache_gha_url \
    set -eu; \
    if [ -s /run/secrets/sccache_gha_token ] && [ -s /run/secrets/sccache_gha_url ]; then \
      export ACTIONS_RUNTIME_TOKEN="$(cat /run/secrets/sccache_gha_token)"; \
      export ACTIONS_RESULTS_URL="$(cat /run/secrets/sccache_gha_url)"; \
      export ACTIONS_CACHE_SERVICE_V2=true; \
      export SCCACHE_GHA_ENABLED=on; \
      export SCCACHE_GHA_VERSION=redseat-rust-docker-v1; \
      export RUSTC_WRAPPER=sccache; \
    fi; \
    mkdir -p src \
      crates/redseat-daemon/src \
      crates/redseat-direct/src \
      crates/redseat-embedding/src \
      crates/redseat-gallery-dl/src \
      crates/redseat-log/src \
      crates/redseat-onnx/src \
      crates/redseat-process/src \
      crates/redseat-recognition/src \
      crates/redseat-tagging/src \
      crates/redseat-video/src \
      crates/redseat-webrtc/src; \
    echo 'fn main() {}' > src/main.rs; \
    echo 'fn main() {}' > crates/redseat-daemon/src/main.rs; \
    for crate in \
      redseat-direct \
      redseat-embedding \
      redseat-gallery-dl \
      redseat-log \
      redseat-onnx \
      redseat-process \
      redseat-recognition \
      redseat-tagging \
      redseat-video \
      redseat-webrtc; do \
      : > "crates/${crate}/src/lib.rs"; \
    done; \
    cargo build --release; \
    if [ "${SCCACHE_GHA_ENABLED:-}" = on ]; then \
      sccache --stop-server; \
    fi; \
    cargo clean --release \
      -p redseat-rust \
      -p redseat-daemon \
      -p redseat-direct \
      -p redseat-embedding \
      -p redseat-gallery-dl \
      -p redseat-log \
      -p redseat-onnx \
      -p redseat-process \
      -p redseat-recognition \
      -p redseat-tagging \
      -p redseat-video \
      -p redseat-webrtc

# Copy real source and rebuild the workspace crates (sccache caches the 10 library crates across builds)
COPY src/ src/
COPY crates/ crates/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=secret,id=sccache_gha_token \
    --mount=type=secret,id=sccache_gha_url \
    set -eu; \
    if [ -s /run/secrets/sccache_gha_token ] && [ -s /run/secrets/sccache_gha_url ]; then \
      export ACTIONS_RUNTIME_TOKEN="$(cat /run/secrets/sccache_gha_token)"; \
      export ACTIONS_RESULTS_URL="$(cat /run/secrets/sccache_gha_url)"; \
      export ACTIONS_CACHE_SERVICE_V2=true; \
      export SCCACHE_GHA_ENABLED=on; \
      export SCCACHE_GHA_VERSION=redseat-rust-docker-v1; \
      export RUSTC_WRAPPER=sccache; \
    fi; \
    cargo build --release; \
    if [ "${SCCACHE_GHA_ENABLED:-}" = on ]; then \
      sccache --stop-server; \
    fi


# Run stage
FROM debian:trixie-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libdav1d7 \
    libjpeg62-turbo \
    libwebp7 \
    libpng16-16t64 \
    libtiff6 \
    libzip5 \
    libltdl7 \
    libgomp1 \
    ffmpeg \
    && rm -rf /var/lib/apt/lists/*


WORKDIR /app
COPY --from=builder /usr/src/redseat-daemon/target/release/redseat-rust /app/redseat-rust
COPY --from=builder /usr/src/redseat-daemon/target/release/redseat-daemon /app/redseat-daemon
EXPOSE 8080
CMD ["./redseat-daemon", "--docker"]
