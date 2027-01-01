//! Clean-room DynamoDB `AttributeValue` model and recursive-descent parser &
//! evaluator for `ConditionExpression`, `UpdateExpression`, `KeyConditionExpression`,
//! `FilterExpression`, and `ProjectionExpression`.
//!
//! Implemented strictly from the public Amazon DynamoDB Low-Level API Reference
//! (`20120810`) specification.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use nest_dataplane_proto::nest::dataplane::v1 as proto;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::{Result, WideColumnError};
use crate::key_codec::{CanonicalDecimal, KeyScalar};

/// Canonical DynamoDB item (`map<attribute_name, AttrValue>`).
pub type Item = BTreeMap<String, AttrValue>;

/// Canonical DynamoDB `AttributeValue` supporting all 10 DynamoDB wire types
/// (`S`, `N`, `B`, `BOOL`, `NULL`, `M`, `L`, `SS`, `NS`, `BS`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    /// UTF-8 string (`{"S": "..."}`).
    S(String),
    /// Exact numeric decimal string (`{"N": "..."}`).
    N(String),
    /// Binary payload (`{"B": "<base64>"}`).
    B(Vec<u8>),
    /// Boolean (`{"BOOL": true|false}`).
    Bool(bool),
    /// Null (`{"NULL": true}`).
    Null,
    /// Nested map (`{"M": {...}}`).
    M(BTreeMap<String, AttrValue>),
    /// Ordered list (`{"L": [...]}`).
    L(Vec<AttrValue>),
    /// String set (`{"SS": [...]}`).
    Ss(Vec<String>),
    /// Number set (`{"NS": [...]}`).
    Ns(Vec<String>),
    /// Binary set (`{"BS": ["<base64>", ...]}`).
    Bs(Vec<Vec<u8>>),
}

impl AttrValue {
    /// Returns the DynamoDB type descriptor string (`"S"`, `"N"`, `"B"`, `"BOOL"`,
    /// `"NULL"`, `"M"`, `"L"`, `"SS"`, `"NS"`, `"BS"`).
    #[must_use]
    pub const fn type_tag(&self) -> &'static str {
        match self {
            Self::S(_) => "S",
            Self::N(_) => "N",
            Self::B(_) => "B",
            Self::Bool(_) => "BOOL",
            Self::Null => "NULL",
            Self::M(_) => "M",
            Self::L(_) => "L",
            Self::Ss(_) => "SS",
            Self::Ns(_) => "NS",
            Self::Bs(_) => "BS",
        }
    }

    /// Converts a scalar attribute (`S`, `N`, or `B`) into a [`KeyScalar`] for key encoding.
    pub fn to_key_scalar(&self) -> Result<KeyScalar> {
        match self {
            Self::S(s) => Ok(KeyScalar::String(s.clone())),
            Self::N(n) => {
                let _ = CanonicalDecimal::parse(n)?;
                Ok(KeyScalar::Number(n.clone()))
            }
            Self::B(b) => Ok(KeyScalar::Binary(b.clone())),
            other => Err(WideColumnError::Validation {
                message: format!(
                    "key attribute must be scalar S, N, or B; got {}",
                    other.type_tag()
                ),
            }),
        }
    }

    /// Constructs an [`AttrValue`] from a [`KeyScalar`].
    #[must_use]
    pub fn from_key_scalar(k: &KeyScalar) -> Self {
        match k {
            KeyScalar::String(s) => Self::S(s.clone()),
            KeyScalar::Number(n) => Self::N(n.clone()),
            KeyScalar::Binary(b) => Self::B(b.clone()),
        }
    }

    /// Converts this value into the generated Protobuf `nest.dataplane.v1.AttributeValue`.
    #[must_use]
    pub fn to_proto(&self) -> proto::AttributeValue {
        let kind = match self {
            Self::S(s) => proto::attribute_value::Kind::S(s.clone()),
            Self::N(n) => proto::attribute_value::Kind::N(n.clone()),
            Self::B(b) => proto::attribute_value::Kind::B(b.clone()),
            Self::Bool(v) => proto::attribute_value::Kind::BoolVal(*v),
            Self::Null => proto::attribute_value::Kind::NullVal(true),
            Self::M(m) => proto::attribute_value::Kind::M(proto::AttributeMap {
                entries: m.iter().map(|(k, v)| (k.clone(), v.to_proto())).collect(),
            }),
            Self::L(l) => proto::attribute_value::Kind::L(proto::AttributeList {
                items: l.iter().map(Self::to_proto).collect(),
            }),
            Self::Ss(vals) => proto::attribute_value::Kind::Ss(proto::StringSet {
                values: vals.clone(),
            }),
            Self::Ns(vals) => proto::attribute_value::Kind::Ns(proto::NumberSet {
                values: vals.clone(),
            }),
            Self::Bs(vals) => proto::attribute_value::Kind::Bs(proto::BinarySet {
                values: vals.clone(),
            }),
        };
        proto::AttributeValue { kind: Some(kind) }
    }

    /// Converts a Protobuf `nest.dataplane.v1.AttributeValue` into [`AttrValue`].
    pub fn from_proto(val: &proto::AttributeValue) -> Result<Self> {
        let Some(ref kind) = val.kind else {
            return Err(WideColumnError::Validation {
                message: "AttributeValue missing oneof kind".to_string(),
            });
        };
        match kind {
            proto::attribute_value::Kind::S(s) => Ok(Self::S(s.clone())),
            proto::attribute_value::Kind::N(n) => {
                let _ = CanonicalDecimal::parse(n)?;
                Ok(Self::N(n.clone()))
            }
            proto::attribute_value::Kind::B(b) => Ok(Self::B(b.clone())),
            proto::attribute_value::Kind::BoolVal(v) => Ok(Self::Bool(*v)),
            proto::attribute_value::Kind::NullVal(_) => Ok(Self::Null),
            proto::attribute_value::Kind::M(m) => {
                let mut out = BTreeMap::new();
                for (k, v) in &m.entries {
                    out.insert(k.clone(), Self::from_proto(v)?);
                }
                Ok(Self::M(out))
            }
            proto::attribute_value::Kind::L(l) => {
                let mut out = Vec::with_capacity(l.items.len());
                for item in &l.items {
                    out.push(Self::from_proto(item)?);
                }
                Ok(Self::L(out))
            }
            proto::attribute_value::Kind::Ss(ss) => Ok(Self::Ss(ss.values.clone())),
            proto::attribute_value::Kind::Ns(ns) => {
                for n in &ns.values {
                    let _ = CanonicalDecimal::parse(n)?;
                }
                Ok(Self::Ns(ns.values.clone()))
            }
            proto::attribute_value::Kind::Bs(bs) => Ok(Self::Bs(bs.values.clone())),
        }
    }

    /// Converts an attribute map to Protobuf `HashMap<String, proto::AttributeValue>`.
    #[must_use]
    pub fn item_to_proto_map(
        item: &Item,
    ) -> std::collections::HashMap<String, proto::AttributeValue> {
        item.iter()
            .map(|(k, v)| (k.clone(), v.to_proto()))
            .collect()
    }

    /// Converts a Protobuf attribute map into a canonical [`Item`].
    pub fn item_from_proto_map(
        map: &std::collections::HashMap<String, proto::AttributeValue>,
    ) -> Result<Item> {
        let mut out = BTreeMap::new();
        for (k, v) in map {
            out.insert(k.clone(), Self::from_proto(v)?);
        }
        Ok(out)
    }

    /// Compares two [`AttrValue`] operands per DynamoDB comparison rules (`S`, `N`, `B`).
    pub fn compare_ordered(&self, other: &Self) -> Result<Ordering> {
        match (self, other) {
            (Self::S(a), Self::S(b)) => Ok(a.as_bytes().cmp(b.as_bytes())),
            (Self::B(a), Self::B(b)) => Ok(a.cmp(b)),
            (Self::N(a), Self::N(b)) => {
                let da = CanonicalDecimal::parse(a)?;
                let db = CanonicalDecimal::parse(b)?;
                Ok(da.cmp_numeric(&db))
            }
            _ => Err(WideColumnError::Validation {
                message: format!(
                    "ordered comparison requires matching scalar types S/N/B; got {} and {}",
                    self.type_tag(),
                    other.type_tag()
                ),
            }),
        }
    }

    /// Checks DynamoDB equality (including canonical numeric equality `"1.0" == "1"`).
    #[must_use]
    pub fn equals_dynamodb(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::N(a), Self::N(b)) => {
                match (CanonicalDecimal::parse(a), CanonicalDecimal::parse(b)) {
                    (Ok(da), Ok(db)) => da.cmp_numeric(&db) == Ordering::Equal,
                    _ => a == b,
                }
            }
            (Self::M(a), Self::M(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .all(|(k, v)| b.get(k).is_some_and(|bv| v.equals_dynamodb(bv)))
            }
            (Self::L(a), Self::L(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.equals_dynamodb(y))
            }
            (Self::Ss(a), Self::Ss(b)) => {
                let sa: BTreeSet<&str> = a.iter().map(String::as_str).collect();
                let sb: BTreeSet<&str> = b.iter().map(String::as_str).collect();
                sa == sb
            }
            (Self::Ns(a), Self::Ns(b)) => {
                let sa: BTreeSet<String> = a
                    .iter()
                    .map(|n| {
                        CanonicalDecimal::parse(n)
                            .map(|d| d.to_canonical_string())
                            .unwrap_or_else(|_| n.clone())
                    })
                    .collect();
                let sb: BTreeSet<String> = b
                    .iter()
                    .map(|n| {
                        CanonicalDecimal::parse(n)
                            .map(|d| d.to_canonical_string())
                            .unwrap_or_else(|_| n.clone())
                    })
                    .collect();
                sa == sb
            }
            (Self::Bs(a), Self::Bs(b)) => {
                let sa: BTreeSet<&[u8]> = a.iter().map(Vec::as_slice).collect();
                let sb: BTreeSet<&[u8]> = b.iter().map(Vec::as_slice).collect();
                sa == sb
            }
            _ => self == other,
        }
    }

    /// Computes DynamoDB `size(attr)` value (string length in UTF-8 bytes, binary byte count,
    /// or element count for sets/lists/maps).
    pub fn dynamodb_size(&self) -> Result<usize> {
        match self {
            Self::S(s) => Ok(s.len()),
            Self::B(b) => Ok(b.len()),
            Self::L(l) => Ok(l.len()),
            Self::M(m) => Ok(m.len()),
            Self::Ss(s) => Ok(s.len()),
            Self::Ns(n) => Ok(n.len()),
            Self::Bs(b) => Ok(b.len()),
            other => Err(WideColumnError::Validation {
                message: format!("size() is not supported on type {}", other.type_tag()),
            }),
        }
    }
}

impl Serialize for AttrValue {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        match self {
            Self::S(v) => map.serialize_entry("S", v)?,
            Self::N(v) => map.serialize_entry("N", v)?,
            Self::B(v) => map.serialize_entry("B", &BASE64_STD.encode(v))?,
            Self::Bool(v) => map.serialize_entry("BOOL", v)?,
            Self::Null => map.serialize_entry("NULL", &true)?,
            Self::M(v) => map.serialize_entry("M", v)?,
            Self::L(v) => map.serialize_entry("L", v)?,
            Self::Ss(v) => map.serialize_entry("SS", v)?,
            Self::Ns(v) => map.serialize_entry("NS", v)?,
            Self::Bs(v) => {
                let encoded: Vec<String> = v.iter().map(|b| BASE64_STD.encode(b)).collect();
                map.serialize_entry("BS", &encoded)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for AttrValue {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        if raw.len() != 1 {
            return Err(serde::de::Error::custom(
                "DynamoDB AttributeValue must be a JSON object with exactly 1 type key",
            ));
        }
        let Some((k, v)) = raw.into_iter().next() else {
            return Err(serde::de::Error::custom("empty AttributeValue"));
        };
        match k.as_str() {
            "S" => Ok(Self::S(
                serde_json::from_value(v).map_err(serde::de::Error::custom)?,
            )),
            "N" => {
                let n: String = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
                CanonicalDecimal::parse(&n).map_err(serde::de::Error::custom)?;
                Ok(Self::N(n))
            }
            "B" => {
                let b64: String = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
                let bytes = BASE64_STD.decode(b64).map_err(serde::de::Error::custom)?;
                Ok(Self::B(bytes))
            }
            "BOOL" => Ok(Self::Bool(
                serde_json::from_value(v).map_err(serde::de::Error::custom)?,
            )),
            "NULL" => {
                let b: bool = serde_json::from_value(v).map_err(serde::de::Error::custom)?;
                if !b {
                    return Err(serde::de::Error::custom("NULL AttributeValue must be true"));
                }
                Ok(Self::Null)
            }
            "M" => Ok(Self::M(
                serde_json::from_value(v).map_err(serde::de::Error::custom)?,
            )),
            "L" => Ok(Self::L(
                serde_json::from_value(v).map_err(serde::de::Error::custom)?,
            )),
            "SS" => Ok(Self::Ss(
                serde_json::from_value(v).map_err(serde::de::Error::custom)?,
            )),
            "NS" => {
                let vals: Vec<String> =
                    serde_json::from_value(v).map_err(serde::de::Error::custom)?;
                for n in &vals {
                    CanonicalDecimal::parse(n).map_err(serde::de::Error::custom)?;
                }
                Ok(Self::Ns(vals))
            }
            "BS" => {
                let vals: Vec<String> =
                    serde_json::from_value(v).map_err(serde::de::Error::custom)?;
                let mut out = Vec::with_capacity(vals.len());
                for b64 in vals {
                    out.push(BASE64_STD.decode(b64).map_err(serde::de::Error::custom)?);
                }
                Ok(Self::Bs(out))
            }
            other => Err(serde::de::Error::custom(format!(
                "unknown DynamoDB AttributeValue type key {other:?}"
            ))),
        }
    }
}

/// Expression evaluation bindings (`ExpressionAttributeNames` & `ExpressionAttributeValues`).
#[derive(Debug, Clone, Default)]
pub struct ExpressionContext {
    /// Substitution map for `#placeholder` attribute name aliases.
    pub names: BTreeMap<String, String>,
    /// Substitution map for `:placeholder` attribute values.
    pub values: BTreeMap<String, AttrValue>,
}

impl ExpressionContext {
    /// Builds an [`ExpressionContext`] from raw maps.
    #[must_use]
    pub fn new(names: BTreeMap<String, String>, values: BTreeMap<String, AttrValue>) -> Self {
        Self { names, values }
    }

    fn resolve_name(&self, raw: &str) -> Result<String> {
        if raw.starts_with('#') {
            self.names
                .get(raw)
                .cloned()
                .ok_or_else(|| WideColumnError::Validation {
                    message: format!("undefined expression attribute name {raw:?}"),
                })
        } else {
            Ok(raw.to_string())
        }
    }

    fn resolve_value(&self, raw: &str) -> Result<AttrValue> {
        self.values
            .get(raw)
            .cloned()
            .ok_or_else(|| WideColumnError::Validation {
                message: format!("undefined expression attribute value {raw:?}"),
            })
    }
}

/// Single step in a DynamoDB document path (`attr`, `a.b`, `a[0]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSegment {
    /// Map attribute name (already resolved via `ExpressionAttributeNames`).
    Attr(String),
    /// Zero-based list element index.
    Index(usize),
}

/// Resolved document path (`a.b[0].c`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrPath(pub Vec<PathSegment>);

impl AttrPath {
    /// Reads the attribute referenced by `self` from `item`, if present.
    #[must_use]
    pub fn get<'a>(&self, item: &'a Item) -> Option<&'a AttrValue> {
        let mut iter = self.0.iter();
        let PathSegment::Attr(first) = iter.next()? else {
            return None;
        };
        let mut cur = item.get(first)?;
        for seg in iter {
            match (cur, seg) {
                (AttrValue::M(map), PathSegment::Attr(k)) => cur = map.get(k)?,
                (AttrValue::L(list), PathSegment::Index(idx)) => cur = list.get(*idx)?,
                _ => return None,
            }
        }
        Some(cur)
    }

    /// Sets the value at `self` inside `item`, creating intermediate maps when needed.
    pub fn set(&self, item: &mut Item, value: AttrValue) -> Result<()> {
        let Some((first, rest)) = self.0.split_first() else {
            return Err(WideColumnError::Validation {
                message: "empty attribute path".to_string(),
            });
        };
        let PathSegment::Attr(root_key) = first else {
            return Err(WideColumnError::Validation {
                message: "attribute path must start with an attribute name".to_string(),
            });
        };
        if rest.is_empty() {
            item.insert(root_key.clone(), value);
            return Ok(());
        }
        let root_val = item.entry(root_key.clone()).or_insert_with(|| {
            if matches!(rest.first(), Some(PathSegment::Index(_))) {
                AttrValue::L(Vec::new())
            } else {
                AttrValue::M(BTreeMap::new())
            }
        });
        set_nested(root_val, rest, value)
    }

    /// Removes the attribute referenced by `self` from `item` (no-op if absent).
    pub fn remove(&self, item: &mut Item) -> Result<()> {
        let Some((first, rest)) = self.0.split_first() else {
            return Err(WideColumnError::Validation {
                message: "empty attribute path".to_string(),
            });
        };
        let PathSegment::Attr(root_key) = first else {
            return Err(WideColumnError::Validation {
                message: "attribute path must start with an attribute name".to_string(),
            });
        };
        if rest.is_empty() {
            item.remove(root_key);
            return Ok(());
        }
        if let Some(root_val) = item.get_mut(root_key) {
            remove_nested(root_val, rest)?;
        }
        Ok(())
    }
}

fn set_nested(cur: &mut AttrValue, path: &[PathSegment], value: AttrValue) -> Result<()> {
    let Some((seg, rest)) = path.split_first() else {
        *cur = value;
        return Ok(());
    };
    match (cur, seg) {
        (AttrValue::M(map), PathSegment::Attr(k)) => {
            if rest.is_empty() {
                map.insert(k.clone(), value);
                Ok(())
            } else {
                let next = map.entry(k.clone()).or_insert_with(|| {
                    if matches!(rest.first(), Some(PathSegment::Index(_))) {
                        AttrValue::L(Vec::new())
                    } else {
                        AttrValue::M(BTreeMap::new())
                    }
                });
                set_nested(next, rest, value)
            }
        }
        (AttrValue::L(list), PathSegment::Index(idx)) => {
            if rest.is_empty() {
                if *idx < list.len() {
                    list[*idx] = value;
                } else {
                    list.push(value);
                }
                Ok(())
            } else {
                if *idx == list.len() {
                    let placeholder = if matches!(rest.first(), Some(PathSegment::Index(_))) {
                        AttrValue::L(Vec::new())
                    } else {
                        AttrValue::M(BTreeMap::new())
                    };
                    list.push(placeholder);
                }
                let elem = list
                    .get_mut(*idx)
                    .ok_or_else(|| WideColumnError::Validation {
                        message: format!("list index {idx} out of bounds"),
                    })?;
                set_nested(elem, rest, value)
            }
        }
        (other, seg) => Err(WideColumnError::Validation {
            message: format!(
                "cannot traverse segment {seg:?} on attribute of type {}",
                other.type_tag()
            ),
        }),
    }
}

fn remove_nested(cur: &mut AttrValue, path: &[PathSegment]) -> Result<()> {
    let Some((seg, rest)) = path.split_first() else {
        return Ok(());
    };
    match (cur, seg) {
        (AttrValue::M(map), PathSegment::Attr(k)) => {
            if rest.is_empty() {
                map.remove(k);
                Ok(())
            } else if let Some(next) = map.get_mut(k) {
                remove_nested(next, rest)
            } else {
                Ok(())
            }
        }
        (AttrValue::L(list), PathSegment::Index(idx)) => {
            if rest.is_empty() {
                if *idx < list.len() {
                    list.remove(*idx);
                }
                Ok(())
            } else if let Some(next) = list.get_mut(*idx) {
                remove_nested(next, rest)
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    NameAlias(String),
    ValueAlias(String),
    NumberLit(usize),
    Dot,
    Comma,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'.' => {
                tokens.push(Token::Dot);
                i += 1;
            }
            b',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'[' => {
                tokens.push(Token::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(Token::RBracket);
                i += 1;
            }
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'=' => {
                tokens.push(Token::Eq);
                i += 1;
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Le);
                    i += 2;
                } else if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    tokens.push(Token::Ne);
                    i += 2;
                } else {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            b'#' | b':' => {
                let prefix = b;
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if i == start + 1 {
                    return Err(WideColumnError::Validation {
                        message: format!("empty placeholder at offset {start} in {input:?}"),
                    });
                }
                let word = input[start..i].to_string();
                if prefix == b'#' {
                    tokens.push(Token::NameAlias(word));
                } else {
                    tokens.push(Token::ValueAlias(word));
                }
            }
            c if c.is_ascii_digit() => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let num =
                    input[start..i]
                        .parse::<usize>()
                        .map_err(|_| WideColumnError::Validation {
                            message: format!("invalid index literal at offset {start}"),
                        })?;
                tokens.push(Token::NumberLit(num));
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_string()));
            }
            other => {
                return Err(WideColumnError::Validation {
                    message: format!(
                        "unexpected character {:?} at offset {i} in expression {input:?}",
                        char::from(other)
                    ),
                });
            }
        }
    }
    Ok(tokens)
}

// ---------------------------------------------------------------------------
// Condition / Filter Expression AST & Parser
// ---------------------------------------------------------------------------

/// Comparison operator supported in DynamoDB condition and filter expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompOp {
    /// `=`
    Eq,
    /// `<>`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

/// Operand in a comparison or function expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operand {
    /// Document path into the evaluated item.
    Path(AttrPath),
    /// Resolved literal value from `ExpressionAttributeValues`.
    Value(AttrValue),
    /// `size(path)` numeric function call.
    Size(AttrPath),
}

/// Parsed DynamoDB boolean condition / filter AST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionExpr {
    /// Logical `AND`.
    And(Box<ConditionExpr>, Box<ConditionExpr>),
    /// Logical `OR`.
    Or(Box<ConditionExpr>, Box<ConditionExpr>),
    /// Logical `NOT`.
    Not(Box<ConditionExpr>),
    /// Binary comparison (`=`, `<>`, `<`, `<=`, `>`, `>=`).
    Compare {
        /// Left-hand operand.
        lhs: Operand,
        /// Comparison operator.
        op: CompOp,
        /// Right-hand operand.
        rhs: Operand,
    },
    /// Inclusive range predicate `operand BETWEEN low AND high`.
    Between {
        /// Target operand.
        target: Operand,
        /// Inclusive lower bound.
        low: Operand,
        /// Inclusive upper bound.
        high: Operand,
    },
    /// Membership predicate `operand IN (v1, v2, ...)`.
    In {
        /// Target operand.
        target: Operand,
        /// Candidate values.
        candidates: Vec<Operand>,
    },
    /// `attribute_exists(path)`.
    AttributeExists(AttrPath),
    /// `attribute_not_exists(path)`.
    AttributeNotExists(AttrPath),
    /// `attribute_type(path, type_value)`.
    AttributeType(AttrPath, AttrValue),
    /// `begins_with(path, prefix_value)`.
    BeginsWith(AttrPath, AttrValue),
    /// `contains(path, operand_value)`.
    Contains(AttrPath, AttrValue),
}

struct Parser<'a> {
    tokens: Vec<Token>,
    pos: usize,
    ctx: &'a ExpressionContext,
}

impl<'a> Parser<'a> {
    fn new(input: &str, ctx: &'a ExpressionContext) -> Result<Self> {
        Ok(Self {
            tokens: tokenize(input)?,
            pos: 0,
            ctx,
        })
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next_tok(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn is_keyword(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s.eq_ignore_ascii_case(kw))
    }

    fn expect_keyword(&mut self, kw: &str) -> Result<()> {
        if self.is_keyword(kw) {
            self.pos += 1;
            Ok(())
        } else {
            Err(WideColumnError::Validation {
                message: format!("expected keyword {kw}, got {:?}", self.peek()),
            })
        }
    }

    fn expect_tok(&mut self, expected: &Token) -> Result<()> {
        match self.next_tok() {
            Some(ref t) if t == expected => Ok(()),
            other => Err(WideColumnError::Validation {
                message: format!("expected token {expected:?}, got {other:?}"),
            }),
        }
    }

    fn parse_path(&mut self) -> Result<AttrPath> {
        let first = match self.next_tok() {
            Some(Token::Ident(s)) => s,
            Some(Token::NameAlias(a)) => self.ctx.resolve_name(&a)?,
            other => {
                return Err(WideColumnError::Validation {
                    message: format!("expected attribute name, got {other:?}"),
                });
            }
        };
        let mut segs = vec![PathSegment::Attr(first)];
        loop {
            match self.peek() {
                Some(Token::Dot) => {
                    self.pos += 1;
                    let part = match self.next_tok() {
                        Some(Token::Ident(s)) => s,
                        Some(Token::NameAlias(a)) => self.ctx.resolve_name(&a)?,
                        other => {
                            return Err(WideColumnError::Validation {
                                message: format!(
                                    "expected nested attribute after '.', got {other:?}"
                                ),
                            });
                        }
                    };
                    segs.push(PathSegment::Attr(part));
                }
                Some(Token::LBracket) => {
                    self.pos += 1;
                    let Some(Token::NumberLit(idx)) = self.next_tok() else {
                        return Err(WideColumnError::Validation {
                            message: "expected numeric list index inside [...]".to_string(),
                        });
                    };
                    self.expect_tok(&Token::RBracket)?;
                    segs.push(PathSegment::Index(idx));
                }
                _ => break,
            }
        }
        Ok(AttrPath(segs))
    }

    fn parse_operand(&mut self) -> Result<Operand> {
        match self.peek() {
            Some(Token::ValueAlias(v)) => {
                let alias = v.clone();
                self.pos += 1;
                Ok(Operand::Value(self.ctx.resolve_value(&alias)?))
            }
            Some(Token::Ident(s)) if s.eq_ignore_ascii_case("size") => {
                // Distinguish `size(...)` function call from attribute literally named `size`.
                if matches!(self.tokens.get(self.pos + 1), Some(Token::LParen)) {
                    self.pos += 2;
                    let path = self.parse_path()?;
                    self.expect_tok(&Token::RParen)?;
                    Ok(Operand::Size(path))
                } else {
                    Ok(Operand::Path(self.parse_path()?))
                }
            }
            _ => Ok(Operand::Path(self.parse_path()?)),
        }
    }

    fn parse_value_operand(&mut self) -> Result<AttrValue> {
        match self.next_tok() {
            Some(Token::ValueAlias(v)) => self.ctx.resolve_value(&v),
            other => Err(WideColumnError::Validation {
                message: format!("expected :value placeholder, got {other:?}"),
            }),
        }
    }

    fn parse_or(&mut self) -> Result<ConditionExpr> {
        let mut lhs = self.parse_and()?;
        while self.is_keyword("OR") {
            self.pos += 1;
            let rhs = self.parse_and()?;
            lhs = ConditionExpr::Or(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<ConditionExpr> {
        let mut lhs = self.parse_not()?;
        while self.is_keyword("AND") {
            self.pos += 1;
            let rhs = self.parse_not()?;
            lhs = ConditionExpr::And(Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_not(&mut self) -> Result<ConditionExpr> {
        if self.is_keyword("NOT") {
            self.pos += 1;
            let inner = self.parse_not()?;
            return Ok(ConditionExpr::Not(Box::new(inner)));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<ConditionExpr> {
        if matches!(self.peek(), Some(Token::LParen)) {
            self.pos += 1;
            let inner = self.parse_or()?;
            self.expect_tok(&Token::RParen)?;
            return Ok(inner);
        }

        // Check boolean functions: attribute_exists, attribute_not_exists, attribute_type, begins_with, contains.
        if let Some(Token::Ident(name)) = self.peek().cloned() {
            if matches!(self.tokens.get(self.pos + 1), Some(Token::LParen)) {
                let lower = name.to_ascii_lowercase();
                match lower.as_str() {
                    "attribute_exists" => {
                        self.pos += 2;
                        let path = self.parse_path()?;
                        self.expect_tok(&Token::RParen)?;
                        return Ok(ConditionExpr::AttributeExists(path));
                    }
                    "attribute_not_exists" => {
                        self.pos += 2;
                        let path = self.parse_path()?;
                        self.expect_tok(&Token::RParen)?;
                        return Ok(ConditionExpr::AttributeNotExists(path));
                    }
                    "attribute_type" => {
                        self.pos += 2;
                        let path = self.parse_path()?;
                        self.expect_tok(&Token::Comma)?;
                        let val = self.parse_value_operand()?;
                        self.expect_tok(&Token::RParen)?;
                        return Ok(ConditionExpr::AttributeType(path, val));
                    }
                    "begins_with" => {
                        self.pos += 2;
                        let path = self.parse_path()?;
                        self.expect_tok(&Token::Comma)?;
                        let val = self.parse_value_operand()?;
                        self.expect_tok(&Token::RParen)?;
                        return Ok(ConditionExpr::BeginsWith(path, val));
                    }
                    "contains" => {
                        self.pos += 2;
                        let path = self.parse_path()?;
                        self.expect_tok(&Token::Comma)?;
                        let val = self.parse_value_operand()?;
                        self.expect_tok(&Token::RParen)?;
                        return Ok(ConditionExpr::Contains(path, val));
                    }
                    _ => {}
                }
            }
        }

        let lhs = self.parse_operand()?;
        if self.is_keyword("BETWEEN") {
            self.pos += 1;
            let low = self.parse_operand()?;
            self.expect_keyword("AND")?;
            let high = self.parse_operand()?;
            return Ok(ConditionExpr::Between {
                target: lhs,
                low,
                high,
            });
        }
        if self.is_keyword("IN") {
            self.pos += 1;
            self.expect_tok(&Token::LParen)?;
            let mut candidates = Vec::new();
            loop {
                candidates.push(self.parse_operand()?);
                if matches!(self.peek(), Some(Token::Comma)) {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.expect_tok(&Token::RParen)?;
            return Ok(ConditionExpr::In {
                target: lhs,
                candidates,
            });
        }

        let op = match self.next_tok() {
            Some(Token::Eq) => CompOp::Eq,
            Some(Token::Ne) => CompOp::Ne,
            Some(Token::Lt) => CompOp::Lt,
            Some(Token::Le) => CompOp::Le,
            Some(Token::Gt) => CompOp::Gt,
            Some(Token::Ge) => CompOp::Ge,
            other => {
                return Err(WideColumnError::Validation {
                    message: format!("expected comparison operator, got {other:?}"),
                });
            }
        };
        let rhs = self.parse_operand()?;
        Ok(ConditionExpr::Compare { lhs, op, rhs })
    }
}

/// Parses a DynamoDB `ConditionExpression` or `FilterExpression` into an AST.
pub fn parse_condition_expression(expr: &str, ctx: &ExpressionContext) -> Result<ConditionExpr> {
    let mut parser = Parser::new(expr, ctx)?;
    let ast = parser.parse_or()?;
    if parser.peek().is_some() {
        return Err(WideColumnError::Validation {
            message: format!(
                "unexpected trailing token {:?} in condition expression {expr:?}",
                parser.peek()
            ),
        });
    }
    Ok(ast)
}

/// Evaluates a parsed [`ConditionExpr`] against an optional existing [`Item`]
/// (`None` models a non-existent row, e.g. for `attribute_not_exists(pk)`).
pub fn evaluate_condition(expr: &ConditionExpr, item: Option<&Item>) -> Result<bool> {
    match expr {
        ConditionExpr::And(a, b) => {
            Ok(evaluate_condition(a, item)? && evaluate_condition(b, item)?)
        }
        ConditionExpr::Or(a, b) => Ok(evaluate_condition(a, item)? || evaluate_condition(b, item)?),
        ConditionExpr::Not(inner) => Ok(!evaluate_condition(inner, item)?),
        ConditionExpr::AttributeExists(path) => Ok(item.and_then(|it| path.get(it)).is_some()),
        ConditionExpr::AttributeNotExists(path) => Ok(item.and_then(|it| path.get(it)).is_none()),
        ConditionExpr::AttributeType(path, expected) => {
            let Some(val) = item.and_then(|it| path.get(it)) else {
                return Ok(false);
            };
            let AttrValue::S(expected_tag) = expected else {
                return Err(WideColumnError::Validation {
                    message: "attribute_type second argument must be string S".to_string(),
                });
            };
            Ok(val.type_tag() == expected_tag.as_str())
        }
        ConditionExpr::BeginsWith(path, prefix) => {
            let Some(val) = item.and_then(|it| path.get(it)) else {
                return Ok(false);
            };
            match (val, prefix) {
                (AttrValue::S(s), AttrValue::S(p)) => Ok(s.starts_with(p.as_str())),
                (AttrValue::B(b), AttrValue::B(p)) => Ok(b.starts_with(p.as_slice())),
                _ => Ok(false),
            }
        }
        ConditionExpr::Contains(path, needle) => {
            let Some(val) = item.and_then(|it| path.get(it)) else {
                return Ok(false);
            };
            match (val, needle) {
                (AttrValue::S(s), AttrValue::S(sub)) => Ok(s.contains(sub.as_str())),
                (AttrValue::Ss(set), AttrValue::S(s)) => Ok(set.iter().any(|x| x == s)),
                (AttrValue::Ns(set), AttrValue::N(n)) => {
                    let target = AttrValue::N(n.clone());
                    Ok(set
                        .iter()
                        .any(|x| AttrValue::N(x.clone()).equals_dynamodb(&target)))
                }
                (AttrValue::Bs(set), AttrValue::B(b)) => Ok(set.iter().any(|x| x == b)),
                (AttrValue::L(list), other) => Ok(list.iter().any(|x| x.equals_dynamodb(other))),
                _ => Ok(false),
            }
        }
        ConditionExpr::Compare { lhs, op, rhs } => {
            let Some(lv) = eval_operand(lhs, item)? else {
                return Ok(false);
            };
            let Some(rv) = eval_operand(rhs, item)? else {
                return Ok(false);
            };
            match op {
                CompOp::Eq => Ok(lv.equals_dynamodb(&rv)),
                CompOp::Ne => Ok(!lv.equals_dynamodb(&rv)),
                CompOp::Lt => Ok(lv.compare_ordered(&rv)? == Ordering::Less),
                CompOp::Le => Ok(lv.compare_ordered(&rv)? != Ordering::Greater),
                CompOp::Gt => Ok(lv.compare_ordered(&rv)? == Ordering::Greater),
                CompOp::Ge => Ok(lv.compare_ordered(&rv)? != Ordering::Less),
            }
        }
        ConditionExpr::Between { target, low, high } => {
            let Some(tv) = eval_operand(target, item)? else {
                return Ok(false);
            };
            let Some(lv) = eval_operand(low, item)? else {
                return Ok(false);
            };
            let Some(hv) = eval_operand(high, item)? else {
                return Ok(false);
            };
            Ok(tv.compare_ordered(&lv)? != Ordering::Less
                && tv.compare_ordered(&hv)? != Ordering::Greater)
        }
        ConditionExpr::In { target, candidates } => {
            let Some(tv) = eval_operand(target, item)? else {
                return Ok(false);
            };
            for c in candidates {
                if let Some(cv) = eval_operand(c, item)? {
                    if tv.equals_dynamodb(&cv) {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
    }
}

fn eval_operand(op: &Operand, item: Option<&Item>) -> Result<Option<AttrValue>> {
    match op {
        Operand::Value(v) => Ok(Some(v.clone())),
        Operand::Path(p) => Ok(item.and_then(|it| p.get(it)).cloned()),
        Operand::Size(p) => match item.and_then(|it| p.get(it)) {
            Some(v) => Ok(Some(AttrValue::N(v.dynamodb_size()?.to_string()))),
            None => Ok(None),
        },
    }
}

// ---------------------------------------------------------------------------
// UpdateExpression AST, Parser & Evaluator (SET, REMOVE, ADD, DELETE)
// ---------------------------------------------------------------------------

/// Value expression on the right-hand side of a `SET path = <value_expr>` clause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetValueExpr {
    /// Direct path or literal operand.
    Operand(Operand),
    /// Numeric addition `lhs + rhs`.
    Add(Operand, Operand),
    /// Numeric subtraction `lhs - rhs`.
    Sub(Operand, Operand),
    /// `if_not_exists(path, fallback)`.
    IfNotExists(AttrPath, Operand),
    /// `list_append(lhs, rhs)`.
    ListAppend(Operand, Operand),
}

/// Individual atomic action parsed from a DynamoDB `UpdateExpression`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateAction {
    /// `SET path = expr`.
    Set(AttrPath, SetValueExpr),
    /// `REMOVE path`.
    Remove(AttrPath),
    /// `ADD path :val` (numeric increment or set union).
    Add(AttrPath, AttrValue),
    /// `DELETE path :set_val` (set element removal).
    Delete(AttrPath, AttrValue),
}

/// Parsed DynamoDB `UpdateExpression`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateExpr {
    /// Ordered list of update actions across `SET`, `REMOVE`, `ADD`, `DELETE` clauses.
    pub actions: Vec<UpdateAction>,
}

/// Parses a DynamoDB `UpdateExpression` supporting `SET`, `REMOVE`, `ADD`, and `DELETE`.
pub fn parse_update_expression(expr: &str, ctx: &ExpressionContext) -> Result<UpdateExpr> {
    let mut p = Parser::new(expr, ctx)?;
    let mut actions = Vec::new();
    let mut seen_clauses = BTreeSet::new();

    while let Some(Token::Ident(clause)) = p.peek().cloned() {
        let upper = clause.to_ascii_uppercase();
        if !matches!(upper.as_str(), "SET" | "REMOVE" | "ADD" | "DELETE") {
            return Err(WideColumnError::Validation {
                message: format!("unexpected clause {clause:?} in UpdateExpression"),
            });
        }
        if !seen_clauses.insert(upper.clone()) {
            return Err(WideColumnError::Validation {
                message: format!("duplicate {upper} clause in UpdateExpression"),
            });
        }
        p.pos += 1;

        match upper.as_str() {
            "SET" => loop {
                let path = p.parse_path()?;
                p.expect_tok(&Token::Eq)?;
                let rhs = parse_set_value(&mut p)?;
                actions.push(UpdateAction::Set(path, rhs));
                if matches!(p.peek(), Some(Token::Comma)) {
                    p.pos += 1;
                } else {
                    break;
                }
            },
            "REMOVE" => loop {
                let path = p.parse_path()?;
                actions.push(UpdateAction::Remove(path));
                if matches!(p.peek(), Some(Token::Comma)) {
                    p.pos += 1;
                } else {
                    break;
                }
            },
            "ADD" => loop {
                let path = p.parse_path()?;
                let val = p.parse_value_operand()?;
                actions.push(UpdateAction::Add(path, val));
                if matches!(p.peek(), Some(Token::Comma)) {
                    p.pos += 1;
                } else {
                    break;
                }
            },
            "DELETE" => loop {
                let path = p.parse_path()?;
                let val = p.parse_value_operand()?;
                actions.push(UpdateAction::Delete(path, val));
                if matches!(p.peek(), Some(Token::Comma)) {
                    p.pos += 1;
                } else {
                    break;
                }
            },
            _ => unreachable!(),
        }
    }

    if p.peek().is_some() {
        return Err(WideColumnError::Validation {
            message: format!(
                "unexpected trailing token {:?} in UpdateExpression",
                p.peek()
            ),
        });
    }
    if actions.is_empty() {
        return Err(WideColumnError::Validation {
            message: "empty UpdateExpression".to_string(),
        });
    }
    Ok(UpdateExpr { actions })
}

fn parse_set_value(p: &mut Parser<'_>) -> Result<SetValueExpr> {
    if let Some(Token::Ident(fn_name)) = p.peek().cloned() {
        if matches!(p.tokens.get(p.pos + 1), Some(Token::LParen)) {
            let lower = fn_name.to_ascii_lowercase();
            if lower == "if_not_exists" {
                p.pos += 2;
                let path = p.parse_path()?;
                p.expect_tok(&Token::Comma)?;
                let fallback = p.parse_operand()?;
                p.expect_tok(&Token::RParen)?;
                return Ok(SetValueExpr::IfNotExists(path, fallback));
            }
            if lower == "list_append" {
                p.pos += 2;
                let a = p.parse_operand()?;
                p.expect_tok(&Token::Comma)?;
                let b = p.parse_operand()?;
                p.expect_tok(&Token::RParen)?;
                return Ok(SetValueExpr::ListAppend(a, b));
            }
        }
    }
    let lhs = p.parse_operand()?;
    match p.peek() {
        Some(Token::Plus) => {
            p.pos += 1;
            let rhs = p.parse_operand()?;
            Ok(SetValueExpr::Add(lhs, rhs))
        }
        Some(Token::Minus) => {
            p.pos += 1;
            let rhs = p.parse_operand()?;
            Ok(SetValueExpr::Sub(lhs, rhs))
        }
        _ => Ok(SetValueExpr::Operand(lhs)),
    }
}

/// Applies a parsed [`UpdateExpr`] to `item` in place.
pub fn apply_update(expr: &UpdateExpr, item: &mut Item) -> Result<()> {
    for action in &expr.actions {
        match action {
            UpdateAction::Set(path, val_expr) => {
                let new_val = eval_set_value(val_expr, item)?;
                path.set(item, new_val)?;
            }
            UpdateAction::Remove(path) => {
                path.remove(item)?;
            }
            UpdateAction::Add(path, delta) => {
                let existing = path.get(item).cloned();
                let updated = match (existing, delta) {
                    (None, AttrValue::N(n)) => {
                        let _ = CanonicalDecimal::parse(n)?;
                        AttrValue::N(n.clone())
                    }
                    (Some(AttrValue::N(cur)), AttrValue::N(d)) => {
                        AttrValue::N(decimal_add(&cur, d)?)
                    }
                    (None, AttrValue::Ss(s)) => AttrValue::Ss(dedup_strings(s)),
                    (Some(AttrValue::Ss(mut cur)), AttrValue::Ss(add)) => {
                        cur.extend(add.iter().cloned());
                        AttrValue::Ss(dedup_strings(&cur))
                    }
                    (None, AttrValue::Ns(n)) => AttrValue::Ns(dedup_strings(n)),
                    (Some(AttrValue::Ns(mut cur)), AttrValue::Ns(add)) => {
                        cur.extend(add.iter().cloned());
                        AttrValue::Ns(dedup_strings(&cur))
                    }
                    (None, AttrValue::Bs(b)) => AttrValue::Bs(dedup_bytes(b)),
                    (Some(AttrValue::Bs(mut cur)), AttrValue::Bs(add)) => {
                        cur.extend(add.iter().cloned());
                        AttrValue::Bs(dedup_bytes(&cur))
                    }
                    _ => {
                        return Err(WideColumnError::Validation {
                            message: "ADD action requires matching number or set types".to_string(),
                        });
                    }
                };
                path.set(item, updated)?;
            }
            UpdateAction::Delete(path, sub) => {
                let Some(existing) = path.get(item).cloned() else {
                    continue;
                };
                match (existing, sub) {
                    (AttrValue::Ss(cur), AttrValue::Ss(rem)) => {
                        let rem_set: BTreeSet<&str> = rem.iter().map(String::as_str).collect();
                        let kept: Vec<String> = cur
                            .into_iter()
                            .filter(|s| !rem_set.contains(s.as_str()))
                            .collect();
                        if kept.is_empty() {
                            path.remove(item)?;
                        } else {
                            path.set(item, AttrValue::Ss(kept))?;
                        }
                    }
                    (AttrValue::Ns(cur), AttrValue::Ns(rem)) => {
                        let rem_vals: Vec<AttrValue> =
                            rem.iter().map(|s| AttrValue::N(s.clone())).collect();
                        let kept: Vec<String> = cur
                            .into_iter()
                            .filter(|n| {
                                let av = AttrValue::N(n.clone());
                                !rem_vals.iter().any(|r| av.equals_dynamodb(r))
                            })
                            .collect();
                        if kept.is_empty() {
                            path.remove(item)?;
                        } else {
                            path.set(item, AttrValue::Ns(kept))?;
                        }
                    }
                    (AttrValue::Bs(cur), AttrValue::Bs(rem)) => {
                        let rem_set: BTreeSet<&[u8]> = rem.iter().map(Vec::as_slice).collect();
                        let kept: Vec<Vec<u8>> = cur
                            .into_iter()
                            .filter(|b| !rem_set.contains(b.as_slice()))
                            .collect();
                        if kept.is_empty() {
                            path.remove(item)?;
                        } else {
                            path.set(item, AttrValue::Bs(kept))?;
                        }
                    }
                    _ => {
                        return Err(WideColumnError::Validation {
                            message: "DELETE action requires matching set types (SS/NS/BS)"
                                .to_string(),
                        });
                    }
                }
            }
        }
    }
    Ok(())
}

fn eval_set_value(expr: &SetValueExpr, item: &Item) -> Result<AttrValue> {
    match expr {
        SetValueExpr::Operand(op) => {
            eval_operand(op, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "referenced attribute in SET expression does not exist".to_string(),
            })
        }
        SetValueExpr::Add(a, b) => {
            let av = eval_operand(a, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "left operand of '+' does not exist".to_string(),
            })?;
            let bv = eval_operand(b, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "right operand of '+' does not exist".to_string(),
            })?;
            match (av, bv) {
                (AttrValue::N(x), AttrValue::N(y)) => Ok(AttrValue::N(decimal_add(&x, &y)?)),
                _ => Err(WideColumnError::Validation {
                    message: "'+' operator requires numeric N operands".to_string(),
                }),
            }
        }
        SetValueExpr::Sub(a, b) => {
            let av = eval_operand(a, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "left operand of '-' does not exist".to_string(),
            })?;
            let bv = eval_operand(b, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "right operand of '-' does not exist".to_string(),
            })?;
            match (av, bv) {
                (AttrValue::N(x), AttrValue::N(y)) => Ok(AttrValue::N(decimal_sub(&x, &y)?)),
                _ => Err(WideColumnError::Validation {
                    message: "'-' operator requires numeric N operands".to_string(),
                }),
            }
        }
        SetValueExpr::IfNotExists(path, fallback) => {
            if let Some(existing) = path.get(item) {
                Ok(existing.clone())
            } else {
                eval_operand(fallback, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                    message: "fallback operand in if_not_exists does not exist".to_string(),
                })
            }
        }
        SetValueExpr::ListAppend(a, b) => {
            let av = eval_operand(a, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "first operand of list_append does not exist".to_string(),
            })?;
            let bv = eval_operand(b, Some(item))?.ok_or_else(|| WideColumnError::Validation {
                message: "second operand of list_append does not exist".to_string(),
            })?;
            match (av, bv) {
                (AttrValue::L(mut la), AttrValue::L(lb)) => {
                    la.extend(lb);
                    Ok(AttrValue::L(la))
                }
                _ => Err(WideColumnError::Validation {
                    message: "list_append requires two list L operands".to_string(),
                }),
            }
        }
    }
}

/// Exact integer/decimal addition for DynamoDB `N` operands (exact for integers up to `i128`
/// and fixed-scale decimals, falling back cleanly to high-precision `f64` for large exponents).
pub fn decimal_add(a: &str, b: &str) -> Result<String> {
    if let (Some((ai, ascale)), Some((bi, bscale))) = (parse_scaled_i128(a), parse_scaled_i128(b)) {
        let scale = ascale.max(bscale);
        if let (Some(ax), Some(bx)) = (
            scale_up_i128(ai, scale - ascale),
            scale_up_i128(bi, scale - bscale),
        ) {
            if let Some(sum) = ax.checked_add(bx) {
                return Ok(format_scaled_i128(sum, scale));
            }
        }
    }
    let af: f64 = a.trim().parse().map_err(|_| WideColumnError::Validation {
        message: format!("invalid number {a:?}"),
    })?;
    let bf: f64 = b.trim().parse().map_err(|_| WideColumnError::Validation {
        message: format!("invalid number {b:?}"),
    })?;
    let sum = af + bf;
    if !sum.is_finite() {
        return Err(WideColumnError::Validation {
            message: "numeric overflow in addition".to_string(),
        });
    }
    Ok(CanonicalDecimal::parse(&sum.to_string())?.to_canonical_string())
}

/// Exact integer/decimal subtraction `a - b` for DynamoDB `N` operands.
pub fn decimal_sub(a: &str, b: &str) -> Result<String> {
    let trimmed = b.trim();
    let negated = if let Some(rest) = trimmed.strip_prefix('-') {
        rest.to_string()
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        format!("-{rest}")
    } else {
        format!("-{trimmed}")
    };
    decimal_add(a, &negated)
}

fn parse_scaled_i128(raw: &str) -> Option<(i128, u32)> {
    let s = raw.trim();
    if s.contains(['e', 'E']) {
        return None;
    }
    let (neg, rest) = if let Some(r) = s.strip_prefix('-') {
        (true, r)
    } else if let Some(r) = s.strip_prefix('+') {
        (false, r)
    } else {
        (false, s)
    };
    let (int_p, frac_p) = match rest.split_once('.') {
        Some((i, f)) => (i, f),
        None => (rest, ""),
    };
    if (int_p.is_empty() && frac_p.is_empty())
        || !int_p.bytes().all(|c| c.is_ascii_digit())
        || !frac_p.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let combined = format!("{int_p}{frac_p}");
    let mag: i128 = combined.parse().ok()?;
    let signed = if neg { mag.checked_neg()? } else { mag };
    let scale = u32::try_from(frac_p.len()).ok()?;
    Some((signed, scale))
}

fn scale_up_i128(val: i128, delta_scale: u32) -> Option<i128> {
    let mut acc = val;
    for _ in 0..delta_scale {
        acc = acc.checked_mul(10)?;
    }
    Some(acc)
}

fn format_scaled_i128(val: i128, scale: u32) -> String {
    if val == 0 {
        return "0".to_string();
    }
    let neg = val < 0;
    let digits = val.unsigned_abs().to_string();
    let scale_usize = scale as usize;
    let raw = if scale_usize == 0 {
        digits
    } else if digits.len() <= scale_usize {
        let pad = "0".repeat(scale_usize - digits.len());
        let frac = format!("{pad}{digits}");
        let trimmed = frac.trim_end_matches('0');
        if trimmed.is_empty() {
            "0".to_string()
        } else {
            format!("0.{trimmed}")
        }
    } else {
        let split = digits.len() - scale_usize;
        let (int_part, frac_part) = digits.split_at(split);
        let trimmed = frac_part.trim_end_matches('0');
        if trimmed.is_empty() {
            int_part.to_string()
        } else {
            format!("{int_part}.{trimmed}")
        }
    };
    if neg && raw != "0" {
        format!("-{raw}")
    } else {
        raw
    }
}

fn dedup_strings(vals: &[String]) -> Vec<String> {
    let set: BTreeSet<String> = vals.iter().cloned().collect();
    set.into_iter().collect()
}

fn dedup_bytes(vals: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let set: BTreeSet<Vec<u8>> = vals.iter().cloned().collect();
    set.into_iter().collect()
}

// ---------------------------------------------------------------------------
// KeyConditionExpression & ProjectionExpression
// ---------------------------------------------------------------------------

/// Sort-key range predicate extracted from a DynamoDB `KeyConditionExpression`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortKeyCondition {
    /// `sk = :v`.
    Eq(KeyScalar),
    /// `sk < :v`.
    Lt(KeyScalar),
    /// `sk <= :v`.
    Le(KeyScalar),
    /// `sk > :v`.
    Gt(KeyScalar),
    /// `sk >= :v`.
    Ge(KeyScalar),
    /// `sk BETWEEN :lo AND :hi`.
    Between(KeyScalar, KeyScalar),
    /// `begins_with(sk, :prefix)`.
    BeginsWith(KeyScalar),
}

impl SortKeyCondition {
    /// Evaluates whether a decoded sort key satisfies this range predicate.
    pub fn matches(&self, sk: &KeyScalar) -> Result<bool> {
        match self {
            Self::Eq(v) => Ok(sk.cmp_same_type(v)? == Ordering::Equal),
            Self::Lt(v) => Ok(sk.cmp_same_type(v)? == Ordering::Less),
            Self::Le(v) => Ok(sk.cmp_same_type(v)? != Ordering::Greater),
            Self::Gt(v) => Ok(sk.cmp_same_type(v)? == Ordering::Greater),
            Self::Ge(v) => Ok(sk.cmp_same_type(v)? != Ordering::Less),
            Self::Between(lo, hi) => Ok(sk.cmp_same_type(lo)? != Ordering::Less
                && sk.cmp_same_type(hi)? != Ordering::Greater),
            Self::BeginsWith(prefix) => match (sk, prefix) {
                (KeyScalar::String(s), KeyScalar::String(p)) => Ok(s.starts_with(p.as_str())),
                (KeyScalar::Binary(b), KeyScalar::Binary(p)) => Ok(b.starts_with(p.as_slice())),
                _ => Err(WideColumnError::Validation {
                    message: "begins_with in KeyConditionExpression requires S or B sort key"
                        .to_string(),
                }),
            },
        }
    }
}

/// Structured result of parsing a DynamoDB `KeyConditionExpression`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeyCondition {
    /// Partition key attribute name.
    pub pk_attr: String,
    /// Partition key equality scalar.
    pub pk_value: KeyScalar,
    /// Optional sort key attribute name and range condition.
    pub sk: Option<(String, SortKeyCondition)>,
}

/// Parses a DynamoDB `KeyConditionExpression` into an equality partition key
/// and an optional sort-key range predicate for contiguous `SlateDB::scan`.
pub fn parse_key_condition(
    expr: &str,
    ctx: &ExpressionContext,
    expected_pk_attr: &str,
    expected_sk_attr: Option<&str>,
) -> Result<ParsedKeyCondition> {
    let ast = parse_condition_expression(expr, ctx)?;
    let clauses = match ast {
        ConditionExpr::And(a, b) => vec![*a, *b],
        single => vec![single],
    };

    let mut pk_value: Option<KeyScalar> = None;
    let mut sk_cond: Option<(String, SortKeyCondition)> = None;

    for clause in clauses {
        match clause {
            ConditionExpr::Compare {
                lhs: Operand::Path(path),
                op,
                rhs: Operand::Value(val),
            } => {
                let attr = single_attr_name(&path)?;
                let scalar = val.to_key_scalar()?;
                if attr == expected_pk_attr {
                    if op != CompOp::Eq {
                        return Err(WideColumnError::Validation {
                            message:
                                "partition key in KeyConditionExpression must use '=' operator"
                                    .to_string(),
                        });
                    }
                    pk_value = Some(scalar);
                } else if expected_sk_attr == Some(attr.as_str()) {
                    let cond = match op {
                        CompOp::Eq => SortKeyCondition::Eq(scalar),
                        CompOp::Lt => SortKeyCondition::Lt(scalar),
                        CompOp::Le => SortKeyCondition::Le(scalar),
                        CompOp::Gt => SortKeyCondition::Gt(scalar),
                        CompOp::Ge => SortKeyCondition::Ge(scalar),
                        CompOp::Ne => {
                            return Err(WideColumnError::Validation {
                                message: "'<>' is not supported in KeyConditionExpression"
                                    .to_string(),
                            });
                        }
                    };
                    sk_cond = Some((attr, cond));
                } else {
                    return Err(WideColumnError::Validation {
                        message: format!(
                            "attribute {attr:?} is not part of key schema (pk={expected_pk_attr:?}, sk={expected_sk_attr:?})"
                        ),
                    });
                }
            }
            ConditionExpr::Between {
                target: Operand::Path(path),
                low: Operand::Value(lo),
                high: Operand::Value(hi),
            } => {
                let attr = single_attr_name(&path)?;
                if expected_sk_attr != Some(attr.as_str()) {
                    return Err(WideColumnError::Validation {
                        message: format!(
                            "BETWEEN in KeyConditionExpression requires sort key, got {attr:?}"
                        ),
                    });
                }
                sk_cond = Some((
                    attr,
                    SortKeyCondition::Between(lo.to_key_scalar()?, hi.to_key_scalar()?),
                ));
            }
            ConditionExpr::BeginsWith(path, val) => {
                let attr = single_attr_name(&path)?;
                if expected_sk_attr != Some(attr.as_str()) {
                    return Err(WideColumnError::Validation {
                        message: format!(
                            "begins_with in KeyConditionExpression requires sort key, got {attr:?}"
                        ),
                    });
                }
                sk_cond = Some((attr, SortKeyCondition::BeginsWith(val.to_key_scalar()?)));
            }
            other => {
                return Err(WideColumnError::Validation {
                    message: format!("unsupported clause in KeyConditionExpression: {other:?}"),
                });
            }
        }
    }

    let pk = pk_value.ok_or_else(|| WideColumnError::Validation {
        message: format!(
            "KeyConditionExpression missing equality on partition key {expected_pk_attr:?}"
        ),
    })?;

    Ok(ParsedKeyCondition {
        pk_attr: expected_pk_attr.to_string(),
        pk_value: pk,
        sk: sk_cond,
    })
}

fn single_attr_name(path: &AttrPath) -> Result<String> {
    if path.0.len() == 1 {
        if let PathSegment::Attr(ref name) = path.0[0] {
            return Ok(name.clone());
        }
    }
    Err(WideColumnError::Validation {
        message: "key condition attribute must be a top-level attribute name".to_string(),
    })
}

/// Applies a DynamoDB `ProjectionExpression` to `item`, returning an item containing
/// only the requested attributes. Returns a clone of `item` when `projection` is empty.
pub fn apply_projection(
    item: &Item,
    projection: Option<&str>,
    ctx: &ExpressionContext,
) -> Result<Item> {
    let Some(raw) = projection.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(item.clone());
    };
    let mut p = Parser::new(raw, ctx)?;
    let mut out = BTreeMap::new();
    loop {
        let path = p.parse_path()?;
        if let Some(val) = path.get(item) {
            path.set(&mut out, val.clone())?;
        }
        if matches!(p.peek(), Some(Token::Comma)) {
            p.pos += 1;
        } else {
            break;
        }
    }
    if p.peek().is_some() {
        return Err(WideColumnError::Validation {
            message: format!("unexpected token {:?} in ProjectionExpression", p.peek()),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attr_value_serde_proto_equality_and_size_cover_all_ten_types() {
        let map = BTreeMap::from([("k".to_string(), AttrValue::S("v".into()))]);
        let all = vec![
            AttrValue::S("hello".into()),
            AttrValue::N("42.50".into()),
            AttrValue::B(vec![1, 2, 3]),
            AttrValue::Bool(true),
            AttrValue::Null,
            AttrValue::M(map.clone()),
            AttrValue::L(vec![AttrValue::S("a".into()), AttrValue::N("1".into())]),
            AttrValue::Ss(vec!["a".into(), "b".into()]),
            AttrValue::Ns(vec!["1.0".into(), "2".into()]),
            AttrValue::Bs(vec![vec![0xAA], vec![0xBB]]),
        ];

        for av in &all {
            let json = serde_json::to_string(av).expect("serialize");
            let back: AttrValue = serde_json::from_str(&json).expect("deserialize");
            assert!(av.equals_dynamodb(&back), "json roundtrip mismatch: {av:?}");

            let p = av.to_proto();
            let p_back = AttrValue::from_proto(&p).expect("from_proto");
            assert!(
                av.equals_dynamodb(&p_back),
                "proto roundtrip mismatch: {av:?}"
            );
            assert!(!av.type_tag().is_empty());
        }

        // Canonical numeric/set equality.
        assert!(AttrValue::N("1.0".into()).equals_dynamodb(&AttrValue::N("1".into())));
        assert!(AttrValue::Ss(vec!["b".into(), "a".into()])
            .equals_dynamodb(&AttrValue::Ss(vec!["a".into(), "b".into()])));
        assert!(AttrValue::Ns(vec!["1.00".into(), "2".into()])
            .equals_dynamodb(&AttrValue::Ns(vec!["2.0".into(), "1".into()])));
        assert!(AttrValue::Bs(vec![vec![2], vec![1]])
            .equals_dynamodb(&AttrValue::Bs(vec![vec![1], vec![2]])));

        // Sizes for all supported types + errors for Bool/Null/N.
        assert_eq!(AttrValue::S("abc".into()).dynamodb_size().expect("s"), 3);
        assert_eq!(AttrValue::B(vec![1, 2]).dynamodb_size().expect("b"), 2);
        assert_eq!(AttrValue::L(vec![]).dynamodb_size().expect("l"), 0);
        assert_eq!(AttrValue::M(map).dynamodb_size().expect("m"), 1);
        assert_eq!(
            AttrValue::Ss(vec!["a".into()]).dynamodb_size().expect("ss"),
            1
        );
        assert_eq!(
            AttrValue::Ns(vec!["1".into()]).dynamodb_size().expect("ns"),
            1
        );
        assert_eq!(AttrValue::Bs(vec![vec![1]]).dynamodb_size().expect("bs"), 1);
        assert!(AttrValue::Bool(true).dynamodb_size().is_err());
        assert!(AttrValue::Null.dynamodb_size().is_err());
        assert!(AttrValue::N("1".into()).dynamodb_size().is_err());

        // KeyScalar conversions & errors.
        let ks = AttrValue::B(vec![9]).to_key_scalar().expect("b scalar");
        assert_eq!(AttrValue::from_key_scalar(&ks), AttrValue::B(vec![9]));
        assert_eq!(
            AttrValue::from_key_scalar(&KeyScalar::String("s".into())),
            AttrValue::S("s".into())
        );
        assert_eq!(
            AttrValue::from_key_scalar(&KeyScalar::Number("7".into())),
            AttrValue::N("7".into())
        );
        assert!(AttrValue::Bool(false).to_key_scalar().is_err());

        // Deserialization error cases.
        for bad_json in [
            r#"{}"#,
            r#"{"S":"a","N":"1"}"#,
            r#"{"NULL":false}"#,
            r#"{"UNKNOWN":"x"}"#,
            r#"{"N":"not-a-num"}"#,
            r#"{"B":"!!!not-b64!!!"}"#,
        ] {
            assert!(
                serde_json::from_str::<AttrValue>(bad_json).is_err(),
                "expected error for {bad_json}"
            );
        }
        assert!(AttrValue::from_proto(&proto::AttributeValue { kind: None }).is_err());
    }

    #[test]
    fn nested_paths_update_actions_decimal_math_and_projection_work() {
        let mut item: Item = BTreeMap::from([
            ("pk".into(), AttrValue::S("p1".into())),
            (
                "nested".into(),
                AttrValue::M(BTreeMap::from([(
                    "arr".into(),
                    AttrValue::L(vec![
                        AttrValue::M(BTreeMap::from([("v".into(), AttrValue::N("10".into()))])),
                        AttrValue::S("rm_me".into()),
                    ]),
                )])),
            ),
            ("ns".into(), AttrValue::Ns(vec!["1".into(), "2".into()])),
            ("bs".into(), AttrValue::Bs(vec![vec![1], vec![2]])),
            ("ss".into(), AttrValue::Ss(vec!["only".into()])),
        ]);

        let ctx = ExpressionContext::new(
            BTreeMap::from([("#v".into(), "v".into())]),
            BTreeMap::from([
                (":n".into(), AttrValue::N("3".into())),
                (":ns_add".into(), AttrValue::Ns(vec!["3".into()])),
                (":ns_del".into(), AttrValue::Ns(vec!["1.0".into()])),
                (":bs_add".into(), AttrValue::Bs(vec![vec![3]])),
                (":bs_del".into(), AttrValue::Bs(vec![vec![1]])),
                (":ss_del".into(), AttrValue::Ss(vec!["only".into()])),
                (":new_ss".into(), AttrValue::Ss(vec!["fresh".into()])),
                (":new_ns".into(), AttrValue::Ns(vec!["9".into()])),
                (":new_bs".into(), AttrValue::Bs(vec![vec![9]])),
            ]),
        );

        let upd = parse_update_expression(
            "SET nested.arr[0].#v = nested.arr[0].#v - :n \
             REMOVE nested.arr[1] \
             ADD ns :ns_add, bs :bs_add, fresh_ss :new_ss, fresh_ns :new_ns, fresh_bs :new_bs \
             DELETE ns :ns_del, bs :bs_del, ss :ss_del",
            &ctx,
        )
        .expect("parse update");
        apply_update(&upd, &mut item).expect("apply");

        let proj = apply_projection(&item, Some("pk, nested.arr[0].#v"), &ctx).expect("project");
        assert_eq!(proj.get("pk"), Some(&AttrValue::S("p1".into())));
        assert!(!item.contains_key("ss"));

        // Scientific / fractional decimal math edge cases.
        assert_eq!(decimal_add("1.25", "0.75").expect("add"), "2");
        assert_eq!(decimal_add("0.005", "0.005").expect("add"), "0.01");
        assert_eq!(decimal_sub("1.5", "-0.5").expect("sub"), "2");
        assert_eq!(decimal_sub("5", "+5").expect("sub"), "0");
        assert_eq!(decimal_add("1e5", "2e5").expect("sci"), "300000");
        assert!(decimal_add("bad", "1").is_err());

        // Contains on string, NS, BS, List, and missing attribute.
        let cctx = ExpressionContext::new(
            BTreeMap::new(),
            BTreeMap::from([
                (":sub".into(), AttrValue::S("p".into())),
                (":num".into(), AttrValue::N("2.0".into())),
                (":bin".into(), AttrValue::B(vec![2])),
                (":lval".into(), AttrValue::S("nope".into())),
            ]),
        );
        let c = parse_condition_expression(
            "contains(pk, :sub) AND contains(ns, :num) AND contains(bs, :bin) AND NOT contains(missing, :lval)",
            &cctx,
        )
        .expect("cond");
        assert!(evaluate_condition(&c, Some(&item)).expect("eval"));
    }

    #[test]
    fn key_condition_all_sort_operators_and_parser_validation_errors() {
        let ctx = ExpressionContext::new(
            BTreeMap::new(),
            BTreeMap::from([
                (":p".into(), AttrValue::S("pk1".into())),
                (":a".into(), AttrValue::S("a".into())),
                (":b".into(), AttrValue::S("b".into())),
                (":c".into(), AttrValue::S("c".into())),
            ]),
        );

        for (expr, probe, expected) in [
            ("pk = :p AND sk = :b", "b", true),
            ("pk = :p AND sk < :b", "a", true),
            ("pk = :p AND sk <= :b", "b", true),
            ("pk = :p AND sk > :b", "c", true),
            ("pk = :p AND sk >= :b", "b", true),
            ("pk = :p AND sk BETWEEN :a AND :c", "b", true),
            ("pk = :p AND begins_with(sk, :a)", "alpha", true),
        ] {
            let parsed = parse_key_condition(expr, &ctx, "pk", Some("sk")).expect(expr);
            let (_, cond) = parsed.sk.expect("sk cond");
            assert_eq!(
                cond.matches(&KeyScalar::String(probe.into()))
                    .expect("match"),
                expected
            );
        }

        // Validation error cases across parsers.
        assert!(parse_key_condition("pk > :p", &ctx, "pk", Some("sk")).is_err());
        assert!(parse_key_condition("pk = :p AND sk <> :a", &ctx, "pk", Some("sk")).is_err());
        assert!(parse_key_condition("other = :p", &ctx, "pk", Some("sk")).is_err());
        assert!(parse_key_condition("sk = :a", &ctx, "pk", Some("sk")).is_err());
        assert!(parse_condition_expression("pk = :missing_val", &ctx).is_err());
        assert!(parse_condition_expression("#missing_name = :p", &ctx).is_err());
        assert!(parse_condition_expression("pk = :p trailing", &ctx).is_err());
        assert!(parse_condition_expression("pk @ :p", &ctx).is_err());
        assert!(parse_update_expression("", &ctx).is_err());
        assert!(parse_update_expression("SET a = :p SET b = :p", &ctx).is_err());
        assert!(parse_update_expression("BOGUS a = :p", &ctx).is_err());
    }

    #[test]
    fn expression_evaluator_error_and_edge_branches() {
        // Binary compare_ordered and type mismatch.
        assert_eq!(
            AttrValue::B(vec![1])
                .compare_ordered(&AttrValue::B(vec![2]))
                .expect("b cmp"),
            Ordering::Less
        );
        assert!(AttrValue::S("a".into())
            .compare_ordered(&AttrValue::N("1".into()))
            .is_err());

        // AttrPath edge errors (empty path, leading index, non-map traverse, remove nested).
        let mut item: Item = BTreeMap::from([
            ("s".into(), AttrValue::S("scalar".into())),
            (
                "m".into(),
                AttrValue::M(BTreeMap::from([("k".into(), AttrValue::S("v".into()))])),
            ),
            (
                "l".into(),
                AttrValue::L(vec![AttrValue::M(BTreeMap::from([(
                    "a".into(),
                    AttrValue::S("1".into()),
                )]))]),
            ),
            ("b".into(), AttrValue::B(vec![1, 2, 3])),
        ]);
        assert!(AttrPath(vec![]).set(&mut item, AttrValue::Null).is_err());
        assert!(AttrPath(vec![PathSegment::Index(0)])
            .set(&mut item, AttrValue::Null)
            .is_err());
        assert!(AttrPath(vec![]).remove(&mut item).is_err());
        assert!(AttrPath(vec![PathSegment::Index(0)])
            .remove(&mut item)
            .is_err());
        assert!(AttrPath(vec![
            PathSegment::Attr("s".into()),
            PathSegment::Attr("child".into())
        ])
        .set(&mut item, AttrValue::Null)
        .is_err());
        assert!(AttrPath(vec![
            PathSegment::Attr("m".into()),
            PathSegment::Attr("k".into())
        ])
        .remove(&mut item)
        .is_ok());
        assert!(AttrPath(vec![
            PathSegment::Attr("l".into()),
            PathSegment::Index(0),
            PathSegment::Attr("a".into())
        ])
        .remove(&mut item)
        .is_ok());
        assert!(AttrPath(vec![
            PathSegment::Attr("m".into()),
            PathSegment::Attr("missing".into()),
            PathSegment::Attr("deep".into())
        ])
        .remove(&mut item)
        .is_ok());
        assert!(AttrPath(vec![PathSegment::Index(0)]).get(&item).is_none());

        // Condition branches: missing attrs return false, binary begins_with, list contains, attribute_type error.
        let ctx = ExpressionContext::new(
            BTreeMap::new(),
            BTreeMap::from([
                (":bp".into(), AttrValue::B(vec![1, 2])),
                (":s".into(), AttrValue::S("x".into())),
                (":n".into(), AttrValue::N("5".into())),
                (":one".into(), AttrValue::N("1".into())),
                (":two".into(), AttrValue::N("2".into())),
            ]),
        );
        for (expr, expected) in [
            ("begins_with(b, :bp)", true),
            ("begins_with(missing, :bp)", false),
            ("begins_with(s, :bp)", false),
            ("attribute_type(missing, :s)", false),
            ("contains(l, :s)", false),
            ("missing = :s", false),
            ("missing BETWEEN :one AND :two", false),
            ("missing IN (:one, :two)", false),
            ("s IN (:one, :two)", false),
            ("size(missing) > :one", false),
            ("size(s) > :one", true),
        ] {
            let ast = parse_condition_expression(expr, &ctx).expect(expr);
            assert_eq!(evaluate_condition(&ast, Some(&item)).expect(expr), expected);
        }
        let bad_at = parse_condition_expression("attribute_type(s, :n)", &ctx).expect("parse");
        assert!(evaluate_condition(&bad_at, Some(&item)).is_err());

        // Update error branches & if_not_exists when attr already exists.
        let mut uitem: Item = BTreeMap::from([
            ("s".into(), AttrValue::S("hi".into())),
            ("n".into(), AttrValue::N("10".into())),
        ]);
        let uctx = ExpressionContext::new(
            BTreeMap::new(),
            BTreeMap::from([
                (":s".into(), AttrValue::S("fallback".into())),
                (":n".into(), AttrValue::N("1".into())),
                (":ss".into(), AttrValue::Ss(vec!["a".into()])),
            ]),
        );
        let ine = parse_update_expression("SET s = if_not_exists(s, :s)", &uctx).expect("ine");
        apply_update(&ine, &mut uitem).expect("apply ine");
        assert_eq!(uitem.get("s"), Some(&AttrValue::S("hi".into())));

        for bad_upd in [
            "SET a = missing",
            "SET a = s + :n",
            "SET a = s - :n",
            "SET a = list_append(s, :s)",
            "ADD s :n",
            "DELETE s :ss",
        ] {
            let ast = parse_update_expression(bad_upd, &uctx).expect(bad_upd);
            assert!(
                apply_update(&ast, &mut uitem).is_err(),
                "expected apply_update err for {bad_upd}"
            );
        }

        // KeyCondition & Projection error branches.
        assert!(parse_key_condition(
            "pk = :s AND other BETWEEN :one AND :two",
            &ctx,
            "pk",
            Some("sk")
        )
        .is_err());
        assert!(
            parse_key_condition("pk = :s AND begins_with(other, :s)", &ctx, "pk", Some("sk"))
                .is_err()
        );
        assert!(parse_key_condition("attribute_exists(pk)", &ctx, "pk", Some("sk")).is_err());
        assert!(parse_key_condition("pk.nested = :s", &ctx, "pk", Some("sk")).is_err());
        assert!(apply_projection(&item, Some("s trailing"), &ctx).is_err());
    }
}
