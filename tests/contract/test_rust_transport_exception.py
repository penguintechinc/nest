"""Contract tests for the Rust transport exception boundary (`nest-db-proxy` vs `svc-*`)."""

import pathlib
import re
import shutil
import subprocess

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
HELM_ROOT = ROOT / "k8s" / "helm"
CLAUDE_MD = ROOT / "CLAUDE.md"

# Ports reserved exclusively for `nest-db-proxy`'s client-compatibility edge.
FORBIDDEN_CLIENT_PORTS = {
    9000,  # S3 REST/XML
    8000,  # DynamoDB HTTP/JSON
    8181,  # Iceberg/Athena REST
    5432,  # PostgreSQL wire
    3306,  # MySQL wire
    27017,  # MongoDB OP_MSG
    6379,  # Valkey RESP2/RESP3
    32010,  # Arrow Flight SQL
    80,  # Plaintext HTTP
    443,  # External HTTPS REST
    8080,  # Generic REST HTTP
}

FORBIDDEN_PORT_NAMES = {
    "http",
    "https",
    "rest",
    "s3",
    "dynamodb",
    "iceberg",
    "athena",
    "postgres",
    "mysql",
    "mongo",
    "valkey",
    "flightsql",
}

ALLOWED_SVC_PORTS = {9090, 50051}


def _check_service_ports(service_doc: dict, source_label: str) -> None:
    spec = service_doc.get("spec") or {}
    for entry in spec.get("ports") or []:
        port = entry.get("port")
        name = str(entry.get("name", "")).lower()
        assert (
            name not in FORBIDDEN_PORT_NAMES
        ), f"{source_label} exposes forbidden client REST/wire port name {name!r}"
        if isinstance(port, int):
            assert port not in FORBIDDEN_CLIENT_PORTS, (
                f"{source_label} exposes client REST/wire port {port}; "
                "only nest-db-proxy may expose client-compatibility ports"
            )
            assert port in ALLOWED_SVC_PORTS or "grpc" in name, (
                f"{source_label} exposes unexpected port {port} ({name!r}); "
                "svc-* Services may only expose gRPC or :9090 health/metrics"
            )


def test_svc_charts_expose_no_client_rest_or_wire_ports() -> None:
    """Every k8s/helm/nest-svc-* chart must expose only gRPC + :9090 health/metrics."""
    svc_charts = sorted(p for p in HELM_ROOT.glob("nest-svc-*") if p.is_dir())
    assert len(svc_charts) >= 1, "expected >= 1 nest-svc-* Helm chart (denominator 0)"

    templates_examined = 0
    services_examined = 0
    helm_bin = shutil.which("helm")

    for chart_dir in svc_charts:
        values_path = chart_dir / "values.yaml"
        assert values_path.is_file(), f"missing values.yaml in {chart_dir}"
        values = yaml.safe_load(values_path.read_text(encoding="utf-8")) or {}

        svc_val = values.get("service") or {}
        if "port" in svc_val and isinstance(svc_val["port"], int):
            assert (
                svc_val["port"] in ALLOWED_SVC_PORTS
            ), f"{chart_dir.name}/values.yaml service.port={svc_val['port']} not in {ALLOWED_SVC_PORTS}"
        for extra_port in svc_val.get("ports") or []:
            if isinstance(extra_port, dict) and isinstance(extra_port.get("port"), int):
                assert extra_port["port"] not in FORBIDDEN_CLIENT_PORTS

        template_files = sorted((chart_dir / "templates").glob("*.yaml"))
        assert len(template_files) >= 1, f"no templates/*.yaml in {chart_dir}"

        for tpl_path in template_files:
            templates_examined += 1
            text = tpl_path.read_text(encoding="utf-8")
            if re.search(r"^\s*kind:\s*Service\s*$", text, re.MULTILINE):
                services_examined += 1
                for match in re.finditer(
                    r"^\s*-?\s*port:\s*(\d+)\b", text, re.MULTILINE
                ):
                    literal_port = int(match.group(1))
                    assert (
                        literal_port not in FORBIDDEN_CLIENT_PORTS
                    ), f"{tpl_path} hardcodes forbidden client port {literal_port}"
                    assert (
                        literal_port in ALLOWED_SVC_PORTS
                    ), f"{tpl_path} hardcodes non-gRPC/metrics port {literal_port}"
                for match in re.finditer(
                    r"^\s*name:\s*([a-zA-Z0-9_-]+)\s*$", text, re.MULTILINE
                ):
                    port_name = match.group(1).lower()
                    assert (
                        port_name not in FORBIDDEN_PORT_NAMES
                    ), f"{tpl_path} declares forbidden port name {port_name!r}"

        if helm_bin is not None:
            rendered = subprocess.run(
                [helm_bin, "template", chart_dir.name, str(chart_dir)],
                capture_output=True,
                text=True,
                check=True,
            )
            for doc in yaml.safe_load_all(rendered.stdout):
                if isinstance(doc, dict) and doc.get("kind") == "Service":
                    _check_service_ports(doc, f"helm template {chart_dir.name}")

    assert templates_examined >= 1, "expected >= 1 template examined"
    assert services_examined >= 1, "expected >= 1 Service template examined"


def test_claude_md_documents_nest_db_proxy_exception() -> None:
    """CLAUDE.md must assign the client-compatibility exception to nest-db-proxy."""
    text = CLAUDE_MD.read_text(encoding="utf-8")
    assert not (
        ROOT / "CLAUDE.local.md"
    ).exists(), "CLAUDE.local.md must not be recreated"
    assert "nest-db-proxy" in text
    for port in (
        ":9000",
        ":8000",
        ":8181",
        ":5432",
        ":3306",
        ":27017",
        ":6379",
        ":32010",
    ):
        assert port in text, f"CLAUDE.md missing nest-db-proxy port {port}"
    assert "Tonic gRPC-only" in text
