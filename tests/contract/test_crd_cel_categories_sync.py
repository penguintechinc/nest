"""Contract: DataResource CRD CEL membership rules, OpenAPI enum, and bundled copy stay synced with apis/v1/categories.yaml."""

from __future__ import annotations

import pathlib
import re

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]


def _load_ssot() -> dict[str, list[str]]:
    raw = yaml.safe_load((ROOT / "apis/v1/categories.yaml").read_text(encoding="utf-8"))
    assert (
        isinstance(raw, dict) and raw
    ), "categories.yaml must define non-empty categories"
    return {str(cat): [str(t) for t in types] for cat, types in raw.items()}


def test_apps_api_categories_byte_matches_ssot() -> None:
    """apps/api/categories.yaml must be byte-identical to apis/v1/categories.yaml."""
    canonical = (ROOT / "apis/v1/categories.yaml").read_bytes()
    bundled = (ROOT / "apps/api/categories.yaml").read_bytes()
    assert (
        canonical == bundled
    ), "apps/api/categories.yaml drifted from apis/v1/categories.yaml"


def test_crd_cel_matches_categories_yaml() -> None:
    """Every category in categories.yaml must have an exact matching CEL clause in dataresource.yaml."""
    ssot = _load_ssot()
    crd_text = (ROOT / "k8s/kustomize/base/crds/dataresource.yaml").read_text(
        encoding="utf-8"
    )
    crd = yaml.safe_load(crd_text)
    spec_props = crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"][
        "spec"
    ]
    validations = spec_props.get("x-kubernetes-validations", [])
    assert validations, "dataresource.yaml missing x-kubernetes-validations"

    rule = "\n".join(str(v.get("rule", "")) for v in validations)
    checked_categories = 0
    for cat, expected_types in ssot.items():
        match = re.search(
            rf"self\.category\s*==\s*'{re.escape(cat)}'\s*&&\s*self\.type\s+in\s+\[([^\]]*)\]",
            rule,
        )
        assert (
            match is not None
        ), f"CRD CEL missing membership clause for category {cat!r}"
        cel_types = [
            t.strip().strip("'") for t in match.group(1).split(",") if t.strip()
        ]
        assert (
            sorted(cel_types) == sorted(expected_types)
        ), f"category {cat!r}: CRD CEL {sorted(cel_types)} != SSOT {sorted(expected_types)}"
        checked_categories += 1

    assert checked_categories == len(ssot) and checked_categories > 0

    # Ensure CRD category enum matches SSOT keys exactly.
    crd_categories = spec_props["properties"]["category"]["enum"]
    assert set(crd_categories) == set(ssot.keys())


def test_openapi_resource_types_match_categories_yaml() -> None:
    """openapi/v1.yaml ResourceType enum must match the union of apis/v1/categories.yaml."""
    ssot = _load_ssot()
    expected_all = {t for types in ssot.values() for t in types}
    openapi = yaml.safe_load((ROOT / "openapi/v1.yaml").read_text(encoding="utf-8"))
    resource_type_schema = openapi["components"]["schemas"]["ResourceType"]
    enum_values = set(resource_type_schema["enum"])
    assert (
        enum_values == expected_all
    ), f"openapi ResourceType enum drift: missing={expected_all - enum_values}, extra={enum_values - expected_all}"
    assert "rockfs" in enum_values
    assert "deprecated" in resource_type_schema["description"].lower()
