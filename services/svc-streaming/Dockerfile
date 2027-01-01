# syntax=docker/dockerfile:1
# svc-streaming production image: rootless, multi-stage, multi-arch (amd64/arm64).
# Build from the workspace root so path deps (crates/nest-gating, crates/nest-grpc) resolve:
#   docker build -f services/svc-streaming/Dockerfile -t svc-streaming:dev .
ARG VERSION=dev

# Stage 1: builder. Pinned to rust 1.98 to match rust-toolchain.toml (channel 1.98.0),
# so rustup does not fetch a second toolchain at build time.
FROM rust:1.98-slim-bookworm@sha256:ff521445a372125ed4f76e1453a1f8098f2d05332d1601d30db1c1f62757e730 AS builder
WORKDIR /workspace

# Dependency layer: all workspace manifests first, stub sources second.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/nest-gating/Cargo.toml crates/nest-gating/Cargo.toml
COPY crates/nest-grpc/Cargo.toml crates/nest-grpc/Cargo.toml
COPY crates/nest-storage-provider/Cargo.toml crates/nest-storage-provider/Cargo.toml
COPY services/svc-streaming/Cargo.toml services/svc-streaming/Cargo.toml
COPY services/svc-storage/Cargo.toml services/svc-storage/Cargo.toml
COPY services/svc-webhooks/Cargo.toml services/svc-webhooks/Cargo.toml
RUN mkdir -p \
      crates/nest-gating/src \
      crates/nest-grpc/src \
      crates/nest-storage-provider/src \
      services/svc-streaming/src \
      services/svc-storage/src \
      services/svc-webhooks/src \
    && echo '' > crates/nest-gating/src/lib.rs \
    && echo '' > crates/nest-grpc/src/lib.rs \
    && echo '' > crates/nest-storage-provider/src/lib.rs \
    && echo '' > services/svc-webhooks/src/lib.rs \
    && echo 'fn main() {}' > services/svc-streaming/src/main.rs \
    && echo 'fn main() {}' > services/svc-storage/src/main.rs \
    && echo 'fn main() {}' > services/svc-webhooks/src/main.rs \
    && cargo build --release --locked -p svc-streaming

# Real sources. Touch every .rs file so Cargo recompiles over the stub artifacts.
COPY crates crates
COPY services/svc-streaming services/svc-streaming
RUN find crates services/svc-streaming -name '*.rs' -exec touch {} + \
    && cargo build --release --locked -p svc-streaming

# Stage 2: runtime. Pinned debian:bookworm-slim, no build tooling.
FROM debian:bookworm-slim@sha256:7c7b2c966bc9ee8cedfeef67e0e279108992c77681fa595db4a9d65c06ccc587
ARG VERSION
LABEL org.opencontainers.image.title="svc-streaming" \
      org.opencontainers.image.version="${VERSION}"

# ca-certificates: kube-client (rustls-native-certs) and PostHog/OTLP over public TLS
# need system roots. Unpinned apt version is intentional (upstream bookworm rebuilds).
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Dedicated non-root service account, uid/gid 1000, no login shell, no home dir.
RUN groupadd -g 1000 appuser \
    && useradd -u 1000 -g 1000 -M -s /usr/sbin/nologin appuser

COPY --from=builder /workspace/target/release/svc-streaming /svc-streaming

# Numeric UID:GID so non-root is verifiable by runAsNonRoot and hadolint (DL3066).
USER 1000:1000
# 9090: gRPC mTLS health surface (grpc.health.v1; zero HTTP endpoints).
EXPOSE 9090
HEALTHCHECK --interval=30s --timeout=3s --retries=3 CMD ["/svc-streaming", "healthcheck"]
CMD ["/svc-streaming"]
