#!/usr/bin/env bash
# scripts/record-gateway-goldens.sh — re-record the Go gateway golden corpus (auth matrix + route goldens)
# that the Python hub-api fold asserts against. Recorders are build-tagged `record`.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

GOLDEN_DIR="${PWD}/apps/api/tests/golden/gateway"
export GOLDEN_DIR

# Wipe previous output so removed cases cannot linger as stale goldens.
rm -rf "${GOLDEN_DIR}/routes" "${GOLDEN_DIR}/auth_matrix.json"
mkdir -p "${GOLDEN_DIR}/routes"

go test -tags record -count=1 -run '^TestRecord' ./services/gateway/...

# Normalize to the repo's prettier style (pre-commit runs `prettier --check` on *.json); idempotent.
npx --no-install prettier --log-level warn --write "${GOLDEN_DIR}/auth_matrix.json" "${GOLDEN_DIR}/routes/*.json"

auth_cases=$(python3 -c 'import json,sys; print(len(json.load(open(sys.argv[1]))))' "${GOLDEN_DIR}/auth_matrix.json")
route_goldens=$(find "${GOLDEN_DIR}/routes" -name '*.json' | wc -l | tr -d ' ')

echo "auth cases: ${auth_cases}"
echo "route goldens: ${route_goldens}"

[ "${auth_cases}" -gt 0 ] || { echo "FAIL: zero auth cases recorded"; exit 1; }
[ "${route_goldens}" -gt 0 ] || { echo "FAIL: zero route goldens recorded"; exit 1; }
