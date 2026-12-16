# Reproducible container build for the Pudge dual-asset faucet service.
# Build context: faucet/ (this directory).
#   docker build -t ghcr.io/retricsu/ckb-faucet:v0.1.2 .
# Multi-arch (e.g. amd64 for a Linux host, arm64 for Apple Silicon):
#   docker buildx build --platform linux/amd64 -t ghcr.io/retricsu/ckb-faucet:v0.1.2 --load .
# Official release (publishes only via the annotated v0.1.2 tag workflow):
#   bash faucet/scripts/publish-ghcr.sh --version v0.1.2   # local build + verify only
#
# The image contains ONLY the release binary and runtime CA/OpenSSL libraries.
# No source tree, local SQLite DBs, .secrets/ key files or browser test
# dependencies are copied (see .dockerignore); keys are mounted at runtime.

ARG RUST_IMAGE=rust:1-slim-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim
# Crate versions are pinned by Cargo.lock (`cargo build --locked`); override
# RUST_IMAGE / RUNTIME_IMAGE with digest-pinned refs for bit-reproducible bases.
# OCI provenance metadata (passed by publish-ghcr.sh and faucet-release.yml;
# declared before FROM so it never invalidates the cargo build cache).
ARG FAUCET_VERSION=v0.1.2
ARG FAUCET_REVISION=unknown
ARG FAUCET_CREATED=unknown
ARG FAUCET_SOURCE=https://github.com/RetricSu/ckb-faucet

FROM ${RUST_IMAGE} AS builder
WORKDIR /build

# Native build prerequisites: libssl-sys (ckb-sdk -> reqwest/native-tls),
# cc/make/perl (bundled libsqlite3-sys + secp256k1 C sources).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates gcc make perl pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock ./

# Compile dependencies into an exportable layer before copying application
# source. Remove the placeholder crate so the real sources always rebuild.
RUN mkdir src \
    && printf 'fn main() {}\n' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked --bin faucet \
    && cargo clean --release --package faucet \
    && rm -r src

COPY migrations ./migrations
COPY static ./static
COPY src ./src

# Default features are empty (real Pudge only): assert `--help` exposes no
# local-mock entry points and bare startup without config fails closed.
RUN cargo build --release --locked --bin faucet \
    && cp /build/target/release/faucet /usr/local/bin/faucet \
    && /usr/local/bin/faucet --help | grep -qi "real Pudge" \
    && ! /usr/local/bin/faucet --help | grep -qi "mock" \
    && ! /usr/local/bin/faucet >/dev/null 2>&1

FROM ${RUNTIME_IMAGE} AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 faucet \
    && useradd --system --uid 10001 --gid faucet --home-dir /nonexistent --shell /usr/sbin/nologin faucet \
    && install -d -o 10001 -g 10001 -m 0755 /var/lib/faucet

# OCI provenance metadata after the apt layer so version/revision bumps do
# not invalidate the runtime package cache.
ARG FAUCET_VERSION
ARG FAUCET_REVISION
ARG FAUCET_CREATED
ARG FAUCET_SOURCE

LABEL org.opencontainers.image.title="Pudge Dual-Asset Faucet" \
      org.opencontainers.image.description="Real Pudge CKB + cWBTC testnet faucet service (release build, no local-mock)" \
      org.opencontainers.image.source="${FAUCET_SOURCE}" \
      org.opencontainers.image.version="${FAUCET_VERSION}" \
      org.opencontainers.image.revision="${FAUCET_REVISION}" \
      org.opencontainers.image.created="${FAUCET_CREATED}"

COPY --from=builder /usr/local/bin/faucet /usr/local/bin/faucet

ENV FAUCET_ADDR=0.0.0.0:3000 \
    FAUCET_DB=/var/lib/faucet/pudge-dual.db

USER 10001:10001
VOLUME ["/var/lib/faucet"]
EXPOSE 3000

# Liveness probe only (architecture §7): /healthz does not touch SQLite,
# wallets or the node. Shell-form CMD expands the port from FAUCET_ADDR.
HEALTHCHECK --interval=5s --timeout=3s --start-period=10s --retries=12 \
    CMD curl -fsS "http://127.0.0.1:${FAUCET_ADDR##*:}/healthz" >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/faucet"]
