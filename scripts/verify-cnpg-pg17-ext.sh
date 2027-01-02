#!/usr/bin/env bash
# Boot cnpg-postgres17-ext in an isolated rootless container and verify
# UID 26, pgvector, pg_documentdb_core, pg_documentdb, and pgmq smoke SQL.
set -euo pipefail

IMAGE="${1:-nest/cnpg-postgres17-ext:test}"
CONTAINER_NAME="nest-pg17-ext-verify-$$"

if command -v docker >/dev/null 2>&1; then
  RUNTIME="docker"
elif command -v podman >/dev/null 2>&1; then
  RUNTIME="podman"
else
  echo "ERROR: neither docker nor podman is available in PATH" >&2
  exit 1
fi

cleanup() {
  "$RUNTIME" rm -f "$CONTAINER_NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

PASS_VAL="$(LC_ALL=C tr -dc 'A-Za-z0-9' </dev/urandom | head -c 24 || true)"
if [ -z "$PASS_VAL" ]; then
  echo "ERROR: failed to generate ephemeral verification password" >&2
  exit 1
fi

"$RUNTIME" run -d \
  --name "$CONTAINER_NAME" \
  -e POSTGRES_USER=postgres \
  -e POSTGRES_DB=postgres \
  -e POSTGRES_PASSWORD="$PASS_VAL" \
  "$IMAGE" \
  -c shared_preload_libraries=pg_stat_statements,pg_documentdb_core,pg_documentdb >/dev/null

uid="$("$RUNTIME" exec "$CONTAINER_NAME" id -u)"
if [ "$uid" != "26" ]; then
  echo "ERROR: expected container UID 26, got '$uid'" >&2
  exit 1
fi

ready=0
for _ in $(seq 1 30); do
  if "$RUNTIME" exec "$CONTAINER_NAME" pg_isready -U postgres >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 1
done
if [ "$ready" -ne 1 ]; then
  echo "ERROR: PostgreSQL failed to become ready within 30s" >&2
  exit 1
fi

"$RUNTIME" exec -i "$CONTAINER_NAME" psql -U postgres -d postgres -v ON_ERROR_STOP=1 <<'SQL'
CREATE EXTENSION vector;
CREATE EXTENSION pg_documentdb_core;
CREATE EXTENSION pg_documentdb;
CREATE EXTENSION pgmq;
SELECT pgmq.create('smoke_q');
SELECT pgmq.send('smoke_q', '{"tenant_uuid":"0193f8a2-7c11-7000-8000-4a91c0ffee01"}'::jsonb);
DO $$
DECLARE
  ext_count integer;
  msg_count integer;
BEGIN
  SELECT count(*) INTO ext_count
  FROM pg_extension
  WHERE extname IN ('vector', 'pg_documentdb_core', 'pg_documentdb', 'pgmq');
  IF ext_count <> 4 THEN
    RAISE EXCEPTION 'expected 4 extensions active, got %', ext_count;
  END IF;

  SELECT count(*) INTO msg_count FROM pgmq.read('smoke_q', 30, 1);
  IF msg_count <> 1 THEN
    RAISE EXCEPTION 'expected 1 message dequeued from smoke_q, got %', msg_count;
  END IF;
END $$;
SQL

echo "OK: cnpg-postgres17-ext verified (UID=26, 4 extensions active, 1 pgmq message dequeued)"
