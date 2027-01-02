#!/usr/bin/env bash
# Unified data-plane OTel 3-signal & logging conformance blocking gate.
# Verifies non-zero OTLP logs, metric data points (including latency histogram
# and required nest_dbproxy_*/nest_lake_* counters), trace spans, and Rust
# tracing-only logging conformance (0 println! in non-test service source).
# Bash 3.2 compatible; zero || true masking; fails loudly on zero counts.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

CRATES_DIR="$ROOT_DIR/crates"
START_LOCAL_SINK=0
SINK_PORT=0
SINK_STATS_URL=""
VERIFY_COVERAGE=0
SELF_TEST=0

SINK_PID=""
TMP_WORK_DIR=""

cleanup() {
  if [ -n "$SINK_PID" ]; then
    kill "$SINK_PID" 2>/dev/null || :
    wait "$SINK_PID" 2>/dev/null || :
  fi
  if [ -n "$TMP_WORK_DIR" ] && [ -d "$TMP_WORK_DIR" ]; then
    rm -rf "$TMP_WORK_DIR"
  fi
}
trap cleanup EXIT INT TERM

usage() {
  cat <<'EOF'
Usage: smoke-unified-dataplane-telemetry.sh [OPTIONS]

Options:
  --start-local-sink        Start a local Python OTLP HTTP/JSON test sink
  --sink-port PORT          Port for local OTLP sink (default: ephemeral 0)
  --sink-stats-url URL      Query an existing OTLP sink stats URL
  --crates-dir DIR          Rust crates directory to scan (default: <repo>/crates)
  --verify-coverage         Run cargo llvm-cov (>=90% lines)
  --self-test               Prove the gate passes on valid OTLP/tracing and fails loudly on zero/missing signals
  -h, --help                Show this help
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --start-local-sink)
      START_LOCAL_SINK=1
      shift
      ;;
    --sink-port)
      shift
      [ "$#" -gt 0 ] || { echo "ERROR: --sink-port requires an argument" >&2; exit 2; }
      SINK_PORT="$1"
      shift
      ;;
    --sink-stats-url)
      shift
      [ "$#" -gt 0 ] || { echo "ERROR: --sink-stats-url requires an argument" >&2; exit 2; }
      SINK_STATS_URL="$1"
      shift
      ;;
    --crates-dir)
      shift
      [ "$#" -gt 0 ] || { echo "ERROR: --crates-dir requires an argument" >&2; exit 2; }
      CRATES_DIR="$1"
      shift
      ;;
    --verify-coverage)
      VERIFY_COVERAGE=1
      shift
      ;;
    --self-test)
      SELF_TEST=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "ERROR: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

start_local_sink() {
  local port_file="$1"
  local requested_port="$2"
  local sink_script="$TMP_WORK_DIR/otlp_sink.py"

  cat >"$sink_script" <<'PY'
import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOCK = threading.Lock()
STATE = {
    "logs_count": 0,
    "metrics_datapoints_count": 0,
    "histogram_count": 0,
    "spans_count": 0,
    "metric_names": {},
}


def _reset_state() -> None:
    with LOCK:
        STATE["logs_count"] = 0
        STATE["metrics_datapoints_count"] = 0
        STATE["histogram_count"] = 0
        STATE["spans_count"] = 0
        STATE["metric_names"] = {}


def _record_logs(payload: dict) -> int:
    count = 0
    for rl in payload.get("resourceLogs", []):
        for sl in rl.get("scopeLogs", []):
            count += len(sl.get("logRecords", []))
    with LOCK:
        STATE["logs_count"] += count
    return count


def _record_metrics(payload: dict) -> int:
    dp_total = 0
    hist_total = 0
    names: dict[str, int] = {}
    for rm in payload.get("resourceMetrics", []):
        for sm in rm.get("scopeMetrics", []):
            for metric in sm.get("metrics", []):
                name = str(metric.get("name", ""))
                dp_count = 0
                if "histogram" in metric:
                    dps = metric["histogram"].get("dataPoints", [])
                    dp_count = len(dps)
                    hist_total += dp_count
                elif "exponentialHistogram" in metric:
                    dps = metric["exponentialHistogram"].get("dataPoints", [])
                    dp_count = len(dps)
                    hist_total += dp_count
                elif "sum" in metric:
                    dp_count = len(metric["sum"].get("dataPoints", []))
                elif "gauge" in metric:
                    dp_count = len(metric["gauge"].get("dataPoints", []))
                elif "summary" in metric:
                    dp_count = len(metric["summary"].get("dataPoints", []))
                dp_total += dp_count
                if name:
                    names[name] = names.get(name, 0) + dp_count
    with LOCK:
        STATE["metrics_datapoints_count"] += dp_total
        STATE["histogram_count"] += hist_total
        for k, v in names.items():
            STATE["metric_names"][k] = STATE["metric_names"].get(k, 0) + v
    return dp_total


def _record_traces(payload: dict) -> int:
    count = 0
    for rs in payload.get("resourceSpans", []):
        for ss in rs.get("scopeSpans", []):
            count += len(ss.get("spans", []))
    with LOCK:
        STATE["spans_count"] += count
    return count


class OtlpHandler(BaseHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:
        return

    def _send_json(self, status: int, body: dict) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:
        if self.path in ("/stats", "/_stats"):
            with LOCK:
                snapshot = {
                    "logs_count": STATE["logs_count"],
                    "metrics_datapoints_count": STATE["metrics_datapoints_count"],
                    "histogram_count": STATE["histogram_count"],
                    "spans_count": STATE["spans_count"],
                    "metric_names": dict(STATE["metric_names"]),
                }
            self._send_json(200, snapshot)
            return
        if self.path == "/healthz":
            self._send_json(200, {"status": "ok"})
            return
        self._send_json(404, {"error": "not found"})

    def do_POST(self) -> None:
        if self.path == "/reset":
            _reset_state()
            self._send_json(200, {"reset": True})
            return
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length > 0 else b"{}"
        try:
            payload = json.loads(raw.decode("utf-8"))
        except Exception as exc:
            self._send_json(400, {"error": f"invalid json: {exc}"})
            return
        if self.path == "/v1/logs":
            _record_logs(payload)
            self._send_json(200, {"partialSuccess": {}})
            return
        if self.path == "/v1/metrics":
            _record_metrics(payload)
            self._send_json(200, {"partialSuccess": {}})
            return
        if self.path == "/v1/traces":
            _record_traces(payload)
            self._send_json(200, {"partialSuccess": {}})
            return
        self._send_json(404, {"error": "not found"})


def main() -> None:
    port_file = sys.argv[1]
    port = int(sys.argv[2])
    server = ThreadingHTTPServer(("127.0.0.1", port), OtlpHandler)
    actual_port = server.server_address[1]
    with open(port_file, "w", encoding="utf-8") as fh:
        fh.write(str(actual_port))
    server.serve_forever()


if __name__ == "__main__":
    main()
PY

  python3 "$sink_script" "$port_file" "$requested_port" &
  SINK_PID="$!"

  local attempts=0
  while [ ! -s "$port_file" ]; do
    attempts=$((attempts + 1))
    if [ "$attempts" -ge 50 ]; then
      echo "OTEL GATE FAIL: local OTLP sink failed to start" >&2
      return 1
    fi
    sleep 0.1
  done
}

verify_otlp_stats() {
  local stats_url="$1"
  python3 - "$stats_url" <<'PY'
import json
import sys
import urllib.request

stats_url = sys.argv[1]
REQUIRED_METRICS = (
    "nest_dbproxy_pinned_sessions_total",
    "nest_dbproxy_rbac_denies_total",
    "nest_dbproxy_qcache_hits_total",
    "nest_lake_bytes_scanned_total",
)

try:
    with urllib.request.urlopen(stats_url, timeout=5) as resp:
        if resp.status != 200:
            sys.stderr.write(f"OTEL GATE FAIL: sink returned HTTP {resp.status}\n")
            sys.exit(1)
        data = json.loads(resp.read().decode("utf-8"))
except Exception as exc:
    sys.stderr.write(f"OTEL GATE FAIL: failed to query OTLP sink {stats_url}: {exc}\n")
    sys.exit(1)

logs_count = int(data.get("logs_count", 0))
dp_count = int(data.get("metrics_datapoints_count", 0))
hist_count = int(data.get("histogram_count", 0))
spans_count = int(data.get("spans_count", 0))
metric_names = data.get("metric_names", {})

print(
    f"OTEL COUNTS: logs={logs_count} metric_datapoints={dp_count} "
    f"histograms={hist_count} spans={spans_count}"
)

failures = []
if logs_count < 1:
    failures.append(f"logs_count={logs_count} (expected >= 1)")
if dp_count < 1:
    failures.append(f"metrics_datapoints_count={dp_count} (expected >= 1)")
if hist_count < 1:
    failures.append(f"histogram_count={hist_count} (expected >= 1 latency histogram)")
if spans_count < 1:
    failures.append(f"spans_count={spans_count} (expected >= 1)")

for name in REQUIRED_METRICS:
    count = int(metric_names.get(name, 0))
    print(f"OTEL METRIC: {name}={count}")
    if count < 1:
        failures.append(f"missing required metric {name} (count={count})")

if failures:
    sys.stderr.write("OTEL GATE FAIL:\n")
    for item in failures:
        sys.stderr.write(f"  - {item}\n")
    sys.exit(1)

print("OTEL GATE PASS: all 3 signals and required metrics verified non-zero")
PY
}

verify_logging_conformance() {
  local crates_dir="$1"
  python3 - "$crates_dir" <<'PY'
import pathlib
import re
import sys

crates_root = pathlib.Path(sys.argv[1])
if not crates_root.is_dir():
    sys.stderr.write(f"LOGGING GATE FAIL: crates directory not found: {crates_root}\n")
    sys.exit(1)

rs_files = sorted(crates_root.glob("*/src/**/*.rs"))
if not rs_files:
    sys.stderr.write(f"LOGGING GATE FAIL: 0 Rust source files examined in {crates_root}\n")
    sys.exit(1)

tracing_re = re.compile(r"(?:\buse\s+tracing\b|\btracing::)")
println_re = re.compile(r"\bprintln!\s*\(")
cfg_test_re = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")

files_scanned = 0
tracing_files = 0
println_hits = []


def strip_cfg_test_modules(source: str) -> str:
    """Strip #[cfg(test)] mod ... { ... } blocks so unit-test helpers do not trigger."""
    out = []
    lines = source.splitlines()
    i = 0
    while i < len(lines):
        if cfg_test_re.search(lines[i]):
            depth = 0
            saw_brace = False
            i += 1
            while i < len(lines):
                for ch in lines[i]:
                    if ch == "{":
                        depth += 1
                        saw_brace = True
                    elif ch == "}":
                        depth -= 1
                i += 1
                if saw_brace and depth <= 0:
                    break
                if not saw_brace and ";" in lines[i - 1]:
                    break
            continue
        out.append(lines[i])
        i += 1
    return "\n".join(out)


for path in rs_files:
    raw = path.read_text(encoding="utf-8", errors="replace")
    files_scanned += 1
    non_test = strip_cfg_test_modules(raw)
    if tracing_re.search(non_test):
        tracing_files += 1
    for lineno, line in enumerate(non_test.splitlines(), start=1):
        stripped = line.lstrip()
        if stripped.startswith("//"):
            continue
        if println_re.search(line):
            println_hits.append(f"{path}:{lineno}")

print(
    f"LOGGING CONFORMANCE: files_scanned={files_scanned} "
    f"tracing_files={tracing_files} println_calls={len(println_hits)}"
)

if files_scanned < 1:
    sys.stderr.write("LOGGING GATE FAIL: 0 files scanned\n")
    sys.exit(1)
if tracing_files < 1:
    sys.stderr.write("LOGGING GATE FAIL: tracing not imported/used in any service source\n")
    sys.exit(1)
if println_hits:
    sys.stderr.write("LOGGING GATE FAIL: hand-rolled println! found in service source:\n")
    for hit in println_hits:
        sys.stderr.write(f"  - {hit}\n")
    sys.exit(1)

print("LOGGING GATE PASS: Rust tracing conformance verified")
PY
}

post_synthetic_otlp() {
  local base_url="$1"
  local include_all="$2"
  python3 - "$base_url" "$include_all" <<'PY'
import json
import sys
import urllib.request

base_url = sys.argv[1].rstrip("/")
include_all = sys.argv[2] == "1"


def post_json(path: str, payload: dict) -> None:
    req = urllib.request.Request(
        f"{base_url}{path}",
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=5) as resp:
        if resp.status != 200:
            raise RuntimeError(f"POST {path} returned {resp.status}")


post_json(
    "/v1/logs",
    {
        "resourceLogs": [
            {
                "scopeLogs": [
                    {
                        "logRecords": [
                            {
                                "severityText": "INFO",
                                "body": {"stringValue": "nest-db-proxy ready"},
                            }
                        ]
                    }
                ]
            }
        ]
    },
)

metrics_list = [
    {
        "name": "nest_dbproxy_pinned_sessions_total",
        "sum": {"dataPoints": [{"asInt": "1"}]},
    },
    {
        "name": "nest_dbproxy_rbac_denies_total",
        "sum": {"dataPoints": [{"asInt": "1"}]},
    },
    {
        "name": "nest_dbproxy_qcache_hits_total",
        "sum": {"dataPoints": [{"asInt": "3"}]},
    },
]
if include_all:
    metrics_list.extend(
        [
            {
                "name": "nest_lake_bytes_scanned_total",
                "sum": {"dataPoints": [{"asInt": "1048576"}]},
            },
            {
                "name": "nest_dbproxy_request_duration_seconds",
                "histogram": {
                    "dataPoints": [
                        {
                            "count": "2",
                            "sum": 0.042,
                            "bucketCounts": ["1", "1", "0"],
                            "explicitBounds": [0.01, 0.1],
                        }
                    ]
                },
            },
        ]
    )

post_json(
    "/v1/metrics",
    {"resourceMetrics": [{"scopeMetrics": [{"metrics": metrics_list}]}]},
)

post_json(
    "/v1/traces",
    {
        "resourceSpans": [
            {
                "scopeSpans": [
                    {
                        "spans": [
                            {
                                "traceId": "4bf92f3577b34da6a3ce929d0e0e4736",
                                "spanId": "00f067aa0ba902b7",
                                "name": "nest.dataplane.v1.QueryService/Execute",
                            }
                        ]
                    }
                ]
            }
        ]
    },
)
PY
}

reset_sink() {
  local base_url="$1"
  python3 - "$base_url" <<'PY'
import sys
import urllib.request

req = urllib.request.Request(f"{sys.argv[1].rstrip('/')}/reset", data=b"{}", method="POST")
with urllib.request.urlopen(req, timeout=5) as resp:
    if resp.status != 200:
        raise RuntimeError(f"reset failed: {resp.status}")
PY
}

run_self_test() {
  TMP_WORK_DIR="$(mktemp -d /tmp/nest-otel-smoke.XXXXXX)"
  local port_file="$TMP_WORK_DIR/sink.port"
  start_local_sink "$port_file" 0
  local actual_port
  actual_port="$(cat "$port_file")"
  local base_url="http://127.0.0.1:${actual_port}"

  echo "=== [self-test 1/4] Positive 3-signal OTLP + Rust tracing conformance ==="
  post_synthetic_otlp "$base_url" "1"
  verify_otlp_stats "${base_url}/stats"
  verify_logging_conformance "$CRATES_DIR"

  echo "=== [self-test 2/4] Negative gate: zero OTLP signals must fail loudly ==="
  reset_sink "$base_url"
  if (verify_otlp_stats "${base_url}/stats") >/dev/null 2>&1; then
    echo "SELF-TEST FAIL: zero-count OTLP stats unexpectedly passed" >&2
    exit 1
  fi
  echo "NEGATIVE CHECK PASS: zero-count OTLP sink rejected loudly"

  echo "=== [self-test 3/4] Negative gate: missing histogram/metric must fail loudly ==="
  post_synthetic_otlp "$base_url" "0"
  if (verify_otlp_stats "${base_url}/stats") >/dev/null 2>&1; then
    echo "SELF-TEST FAIL: incomplete metrics unexpectedly passed" >&2
    exit 1
  fi
  echo "NEGATIVE CHECK PASS: missing histogram & nest_lake_bytes_scanned_total rejected loudly"

  echo "=== [self-test 4/4] Negative gate: println! in service source must fail loudly ==="
  local bad_crates="$TMP_WORK_DIR/bad_crates"
  mkdir -p "$bad_crates/demo/src"
  cat >"$bad_crates/demo/src/lib.rs" <<'RS'
use tracing::info;
pub fn bad() {
    info!("ok");
    println!("leaked stdout");
}
RS
  if (verify_logging_conformance "$bad_crates") >/dev/null 2>&1; then
    echo "SELF-TEST FAIL: println! in service source unexpectedly passed" >&2
    exit 1
  fi
  echo "NEGATIVE CHECK PASS: println! in service source rejected loudly"
  echo "SELF-TEST PASS: positive and negative gate proofs succeeded"
}

if [ "$SELF_TEST" -eq 1 ]; then
  run_self_test
  exit 0
fi

TMP_WORK_DIR="$(mktemp -d /tmp/nest-otel-smoke.XXXXXX)"

if [ "$START_LOCAL_SINK" -eq 1 ]; then
  port_file="$TMP_WORK_DIR/sink.port"
  start_local_sink "$port_file" "$SINK_PORT"
  actual_port="$(cat "$port_file")"
  SINK_STATS_URL="http://127.0.0.1:${actual_port}/stats"
  export OTEL_EXPORTER_OTLP_ENDPOINT="http://127.0.0.1:${actual_port}"
  export OTEL_EXPORTER_OTLP_PROTOCOL="http/protobuf"
  echo "Started local OTLP HTTP/JSON test sink at $OTEL_EXPORTER_OTLP_ENDPOINT"
fi

if [ -z "$SINK_STATS_URL" ]; then
  echo "ERROR: provide --sink-stats-url URL, --start-local-sink, or --self-test" >&2
  exit 2
fi

verify_otlp_stats "$SINK_STATS_URL"
verify_logging_conformance "$CRATES_DIR"

if [ "$VERIFY_COVERAGE" -eq 1 ]; then
  echo "Running workspace coverage gate (>= 90% lines)..."
  (
    cd "$ROOT_DIR"
    cargo llvm-cov --workspace --ignore-filename-regex 'src/(main|lease_io|otlp)\.rs' --fail-under-lines 90
  )
fi
