# syntax=docker/dockerfile:1
# svc-query production image: rootless, multi-stage, multi-arch (amd64/arm64).
# Build from the workspace root so path deps (crates/nest-gating) resolve:
#   docker build -f services/svc-query/Dockerfile -t svc-query:dev .
ARG VERSION=dev

# Stage 1: builder. Pinned to rust 1.98 to match rust-toolchain.toml (channel 1.98.0).
FROM rust:1.98-slim-bookworm@sha256:ff521445a372125ed4f76e1453a1f8098f2d05332d1601d30db1c1f62757e730 AS builder
WORKDIR /workspace

# Dependency layer: manifests first, stub sources second.
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/nest-gating/Cargo.toml crates/nest-gating/Cargo.toml
COPY services/svc-query/Cargo.toml services/svc-query/Cargo.toml
RUN mkdir -p crates/nest-gating/src services/svc-query/src \
    && echo '' > crates/nest-gating/src/lib.rs \
    && echo 'fn main() {}' > services/svc-query/src/main.rs \
    && cargo build --release --locked -p svc-query

# Real sources. Touch every .rs file so cargo recompiles past the stub layer.
COPY crates/nest-gating crates/nest-gating
COPY services/svc-query services/svc-query
RUN find crates/nest-gating services/svc-query -name '*.rs' -exec touch {} + \
    && cargo build --release --locked -p svc-query

# Stage 2: runtime. Pinned debian:bookworm-slim, no build tooling.
FROM debian:bookworm-slim@sha256:7c7b2c966bc9ee8cedfeef67e0e279108992c77681fa595db4a9d65c06ccc587
ARG VERSION
LABEL org.opencontainers.image.title="svc-query" \
      org.opencontainers.image.version="${VERSION}"

# ca-certificates for kube-client (rustls) and OTLP/PostHog TLS.
# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Dedicated non-root service account, uid/gid 1000, no login shell, no home dir.
RUN groupadd -g 1000 appuser \
    && useradd -u 1000 -g 1000 -M -s /usr/sbin/nologin appuser

COPY --from=builder /workspace/target/release/svc-query /svc-query
COPY services/svc-query/THIRD_PARTY_NOTICES.txt /usr/share/licenses/nest-svc-query/NOTICE

# Numeric UID:GID so non-root is verifiable by runAsNonRoot and hadolint.
USER 1000:1000
# 9090: health/readiness/metrics; 50051: internal gRPC health/control.
EXPOSE 9090 50051
CMD ["/svc-query"]
