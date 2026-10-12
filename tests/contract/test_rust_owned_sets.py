"""Contract: Go controller's NEST_RUST_OWNED_TYPES == union of Rust svc-* sets."""

import pathlib

import yaml

ROOT = pathlib.Path(__file__).resolve().parents[2]
RUST_CHARTS = ["nest-svc-streaming", "nest-svc-storage"]


def _set(path):
    """Parse the comma-separated owned-type set from a chart's values.yaml env."""
    raw = yaml.safe_load(path.read_text())["env"]["NEST_RUST_OWNED_TYPES"]
    return {t.strip() for t in raw.split(",") if t.strip()}


def _rust_sets():
    return {
        c: _set(ROOT / f"k8s/helm/{c}/values.yaml")
        for c in RUST_CHARTS
        if (ROOT / f"k8s/helm/{c}/values.yaml").exists()
    }


def test_go_set_is_union_of_rust_sets():
    go = _set(ROOT / "k8s/helm/nest-controller/values.yaml")
    rust = _rust_sets()
    assert rust, "no rust chart values examined (denominator 0)"
    assert go == set().union(*rust.values())


def test_rust_sets_pairwise_disjoint():
    sets = list(_rust_sets().values())
    assert sets, "denominator 0"
    seen = set()
    for s in sets:
        assert not (seen & s)
        seen |= s
