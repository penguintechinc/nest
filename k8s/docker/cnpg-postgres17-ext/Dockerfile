# syntax=docker/dockerfile:1.7
# Custom rootless CloudNativePG PostgreSQL 17 image with pgvector,
# microsoft/documentdb (pg_documentdb_core + pg_documentdb), and pgmq.

FROM ghcr.io/cloudnative-pg/postgresql:17.2@sha256:61d2b391e3e324d05edc6c65c555989a7c544ddb72ef271b3abd4a35b57942b1 AS builder

# hadolint ignore=DL3002
USER root
SHELL ["/bin/bash", "-o", "pipefail", "-c"]

ARG PGVECTOR_VERSION=0.8.0
# NOTE: Populate real SHA256 build args in CI before building (codeload.github.com is blocked in offline sandbox).
ARG PGVECTOR_SHA256=""
ARG DOCUMENTDB_VERSION=0.102.0
ARG DOCUMENTDB_SHA256=""
ARG PGMQ_VERSION=1.5.0
ARG PGMQ_SHA256=""

# hadolint ignore=DL3008
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    ca-certificates \
    clang \
    cmake \
    curl \
    libbson-dev \
    libkrb5-dev \
    libssl-dev \
    pkg-config \
    postgresql-server-dev-17 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# 1. pgvector (PostgreSQL License)
RUN test -n "${PGVECTOR_SHA256}" \
    && curl -fsSL -o pgvector.tar.gz \
        "https://github.com/pgvector/pgvector/archive/refs/tags/v${PGVECTOR_VERSION}.tar.gz" \
    && echo "${PGVECTOR_SHA256}  pgvector.tar.gz" | sha256sum -c - \
    && tar -xzf pgvector.tar.gz \
    && make -C "pgvector-${PGVECTOR_VERSION}" -j"$(nproc)" \
    && make -C "pgvector-${PGVECTOR_VERSION}" install

# 2. microsoft/documentdb (MIT License: pg_documentdb_core + pg_documentdb)
RUN test -n "${DOCUMENTDB_SHA256}" \
    && curl -fsSL -o documentdb.tar.gz \
        "https://github.com/microsoft/documentdb/archive/refs/tags/v${DOCUMENTDB_VERSION}.tar.gz" \
    && echo "${DOCUMENTDB_SHA256}  documentdb.tar.gz" | sha256sum -c - \
    && tar -xzf documentdb.tar.gz \
    && make -C "documentdb-${DOCUMENTDB_VERSION}" -j"$(nproc)" \
    && make -C "documentdb-${DOCUMENTDB_VERSION}" install

# 3. tembo-io/pgmq (PostgreSQL / MIT License: pure SQL/PLpgSQL queue extension)
RUN test -n "${PGMQ_SHA256}" \
    && curl -fsSL -o pgmq.tar.gz \
        "https://github.com/tembo-io/pgmq/archive/refs/tags/v${PGMQ_VERSION}.tar.gz" \
    && echo "${PGMQ_SHA256}  pgmq.tar.gz" | sha256sum -c - \
    && tar -xzf pgmq.tar.gz \
    && make -C "pgmq-${PGMQ_VERSION}/pgmq-extension" install

FROM ghcr.io/cloudnative-pg/postgresql:17.2@sha256:61d2b391e3e324d05edc6c65c555989a7c544ddb72ef271b3abd4a35b57942b1

COPY --from=builder /usr/lib/postgresql/17/lib/ /usr/lib/postgresql/17/lib/
COPY --from=builder /usr/share/postgresql/17/extension/ /usr/share/postgresql/17/extension/
COPY THIRD_PARTY_NOTICES.txt /usr/share/licenses/nest-pg17-ext/NOTICE

USER 26:26

HEALTHCHECK --interval=10s --timeout=3s --start-period=15s --retries=3 \
    CMD ["pg_isready", "-U", "postgres"]
