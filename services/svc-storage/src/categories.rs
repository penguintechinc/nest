//! SSOT category/type mapping for `svc-storage`. Embeds `apis/v1/categories.yaml`
//! (the single source of truth shared with Go/Python/CRD CEL) so the controller
//! never hand-maintains a parallel type list; drift is caught by tests.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use crate::error::{Error, Result};

/// The SSOT YAML, embedded at compile time. The T18 Dockerfile must COPY
/// `apis/v1/categories.yaml` into the build context for this to resolve.
const CATEGORIES_YAML: &str = include_str!("../../../apis/v1/categories.yaml");

/// Parsed SSOT: category -> engine type strings. A parse failure is held as
/// `Err` and surfaced by [`init`] at startup instead of panicking in the lazy.
static CATEGORIES: LazyLock<std::result::Result<BTreeMap<String, Vec<String>>, String>> =
    LazyLock::new(|| parse(CATEGORIES_YAML).map_err(|e| e.to_string()));

/// Parses categories YAML into a category -> types map; malformed input is an
/// `Error::Config` (startup failure), never a panic.
fn parse(raw: &str) -> Result<BTreeMap<String, Vec<String>>> {
    serde_saphyr::from_str(raw).map_err(|e| Error::Config(format!("categories.yaml: {e}")))
}

/// Forces the embedded SSOT to parse and returns `Error::Config` if it is
/// malformed. `main` calls this once at startup so failures surface cleanly.
pub fn init() -> Result<()> {
    match &*CATEGORIES {
        Ok(_) => Ok(()),
        Err(e) => Err(Error::Config(e.clone())),
    }
}

/// The two categories `svc-storage` owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// Object/bucket storage.
    Object,
    /// Block/file volume storage.
    Volume,
}

impl Category {
    /// The SSOT category key for this variant.
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Object => "object",
            Category::Volume => "volume",
        }
    }
}

/// Returns the SSOT category for an engine type string (any category, not
/// only object/volume), or `None` if unknown or the SSOT failed to parse.
pub fn category_for_type(ty: &str) -> Option<&'static str> {
    let map = CATEGORIES.as_ref().ok()?;
    map.iter()
        .find(|(_, types)| types.iter().any(|t| t == ty))
        .map(|(cat, _)| cat.as_str())
}

/// Returns every engine type listed under `category` in the SSOT (empty if
/// the category is unknown or the SSOT failed to parse).
pub fn types_in_category(category: &str) -> Vec<&'static str> {
    CATEGORIES
        .as_ref()
        .ok()
        .and_then(|m| m.get(category))
        .map(|v| v.iter().map(String::as_str).collect())
        .unwrap_or_default()
}

/// Reconcile strategy bucket for a type: in-cluster kinds vs. external
/// cloud block/object providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// In-cluster object store (Rook-Ceph RGW).
    Object,
    /// In-cluster block PVC.
    PvcBlock,
    /// In-cluster file PVC.
    PvcFile,
    /// In-cluster shared filesystem.
    Filesystem,
    /// External cloud block volume.
    ExternalBlock,
    /// External cloud object bucket.
    ExternalObject,
}

/// P2a-owned types: 4 in-cluster + 13 external (nfs/iscsi are P2b, excluded).
pub const P2A_TYPES: &[&str] = &[
    "object",
    "pvc/block",
    "pvc/file",
    "filesystem",
    "s3",
    "gcs",
    "azure-blob",
    "do-spaces",
    "vultr-object",
    "linode-object",
    "s3-compat",
    "ebs",
    "azure-disk",
    "gcp-disk",
    "do-volume",
    "vultr-block",
    "linode-block",
];

/// External cloud block-volume engine types.
pub const EXTERNAL_BLOCK_TYPES: &[&str] = &[
    "ebs",
    "azure-disk",
    "gcp-disk",
    "do-volume",
    "vultr-block",
    "linode-block",
];

/// External cloud object-bucket engine types.
pub const EXTERNAL_OBJECT_TYPES: &[&str] = &[
    "s3",
    "gcs",
    "azure-blob",
    "do-spaces",
    "vultr-object",
    "linode-object",
    "s3-compat",
];

/// Maps an engine type to its reconcile [`Kind`], or `None` if not P2a-owned.
pub fn kind_of(ty: &str) -> Option<Kind> {
    match ty {
        "object" => Some(Kind::Object),
        "pvc/block" => Some(Kind::PvcBlock),
        "pvc/file" => Some(Kind::PvcFile),
        "filesystem" => Some(Kind::Filesystem),
        t if EXTERNAL_BLOCK_TYPES.contains(&t) => Some(Kind::ExternalBlock),
        t if EXTERNAL_OBJECT_TYPES.contains(&t) => Some(Kind::ExternalObject),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn p2a_types_are_exactly_object_volume_minus_nfs_iscsi() {
        let ssot: BTreeSet<&str> = ["object", "volume"]
            .iter()
            .flat_map(|c| types_in_category(c))
            .collect();
        let p2a: BTreeSet<&str> = P2A_TYPES.iter().copied().collect();
        let expected: BTreeSet<&str> = ssot
            .into_iter()
            .filter(|t| *t != "nfs" && *t != "iscsi")
            .collect();
        assert_eq!(p2a, expected);
        assert_eq!(p2a.len(), 17);
        assert_eq!(P2A_TYPES.len(), 17, "no duplicate entries");
    }

    #[test]
    fn external_types_map_to_object_or_volume() {
        for t in EXTERNAL_BLOCK_TYPES {
            assert_eq!(category_for_type(t), Some("volume"), "{t}");
        }
        for t in EXTERNAL_OBJECT_TYPES {
            assert_eq!(category_for_type(t), Some("object"), "{t}");
        }
        assert_eq!(EXTERNAL_BLOCK_TYPES.len() + EXTERNAL_OBJECT_TYPES.len(), 13);
    }

    #[test]
    fn category_for_type_covers_other_categories_and_unknown() {
        assert_eq!(category_for_type("postgres"), Some("database"));
        assert_eq!(category_for_type("kafka"), Some("streaming"));
        assert_eq!(category_for_type("nfs"), Some("volume"));
        assert_eq!(category_for_type("nope"), None);
        assert!(types_in_category("nope").is_empty());
    }

    #[test]
    fn kind_of_covers_every_p2a_type_and_rejects_others() {
        for t in P2A_TYPES {
            assert!(kind_of(t).is_some(), "{t}");
        }
        assert_eq!(kind_of("object"), Some(Kind::Object));
        assert_eq!(kind_of("pvc/block"), Some(Kind::PvcBlock));
        assert_eq!(kind_of("pvc/file"), Some(Kind::PvcFile));
        assert_eq!(kind_of("filesystem"), Some(Kind::Filesystem));
        assert_eq!(kind_of("ebs"), Some(Kind::ExternalBlock));
        assert_eq!(kind_of("s3"), Some(Kind::ExternalObject));
        assert_eq!(kind_of("nfs"), None);
        assert_eq!(kind_of("iscsi"), None);
        assert_eq!(kind_of("postgres"), None);
    }

    #[test]
    fn category_enum_strings() {
        assert_eq!(Category::Object.as_str(), "object");
        assert_eq!(Category::Volume.as_str(), "volume");
    }

    #[test]
    fn embedded_ssot_initializes() {
        init().expect("embedded categories.yaml must parse");
    }

    #[test]
    fn malformed_yaml_is_config_error_not_panic() {
        let err = parse("object: [unterminated").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err}");
        let err = parse("object: notalist").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err}");
    }
}
