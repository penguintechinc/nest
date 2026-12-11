"""Type→category mapping for the API, loaded from the image-bundled SSOT copy.

The canonical source is apis/v1/categories.yaml; apps/api/categories.yaml is a
drift-tested byte copy shipped in the container (the Go tree is not present at
runtime). See tests/test_categories_sync.py.
"""

from __future__ import annotations

from pathlib import Path

import yaml

_MAP_PATH = Path(__file__).with_name("categories.yaml")

_category_to_types: dict[str, list[str]] = yaml.safe_load(_MAP_PATH.read_text())
_TYPE_TO_CATEGORY: dict[str, str] = {
    t: cat for cat, types in _category_to_types.items() for t in types
}

CATEGORIES: frozenset[str] = frozenset(_category_to_types.keys())


def category_for_type(engine_type: str) -> str | None:
    """Return the category owning ``engine_type``, or None if unknown."""
    return _TYPE_TO_CATEGORY.get(engine_type)


def all_types() -> frozenset[str]:
    """Return every engine type across all categories in the SSOT map.

    Callers should derive their accepted-type sets from this rather than
    hardcoding a list, so the API's validation surface can never drift from
    the categories.yaml SSOT (see test_categories_sync.py).
    """
    return frozenset(_TYPE_TO_CATEGORY.keys())


# Cloud-native storage types: always origination=external (no in-cluster
# reconciler exists for them). Mirrors apis/v1/storage_types.go
# CloudStorageTypes; drift-tested in tests/test_categories_sync.py.
CLOUD_STORAGE_TYPES: frozenset[str] = frozenset(
    {
        "ebs",
        "azure-disk",
        "gcp-disk",
        "s3",
        "gcs",
        "azure-blob",
        "do-spaces",
        "do-volume",
        "vultr-object",
        "vultr-block",
        "linode-object",
        "linode-block",
        "s3-compat",
    }
)


def is_cloud_storage_type(engine_type: str) -> bool:
    """Return True if ``engine_type`` is a cloud-native (external-only) type."""
    return engine_type in CLOUD_STORAGE_TYPES
