# syntax=docker/dockerfile:1
FROM rust:1.98-slim-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 appuser \
    && useradd --uid 10001 --gid 10001 --shell /sbin/nologin --create-home appuser

COPY --from=builder /src/target/release/svc-webhooks /usr/local/bin/svc-webhooks

USER appuser
EXPOSE 8088

ENTRYPOINT ["/usr/local/bin/svc-webhooks"]
