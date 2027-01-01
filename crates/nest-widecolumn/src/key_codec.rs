//! Order-preserving composite key codec for `nest-widecolumn`.
//!
//! Encodes `(TablePk(u64), PartitionKey, Option<SortKey>)` and secondary index
//! keys into byte-lexicographical sequences so `SlateDB::scan(start..end)` matches
//! DynamoDB `SortKey` ordering across negative/decimal numbers, UTF-8 strings,
//! and arbitrary binary keys.

use std::cmp::Ordering;

use crate::error::{Result, WideColumnError};

/// Keyspace namespace tag separating primary table rows, local/global secondary
/// indexes, and two-phase OCC transaction intent records inside a shard LSM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum KeyNamespace {
    /// Primary table item rows: `[0x01 || table_pk || pk || sk?]`.
    PrimaryItem = 0x01,
    /// Synchronous Local Secondary Index rows: `[0x02 || table_pk || idx_id || pk || lsi_sk || base_sk?]`.
    LocalIndex = 0x02,
    /// Asynchronous Global Secondary Index rows: `[0x03 || table_pk || idx_id || gsi_pk || gsi_sk? || base_pk || base_sk?]`.
    GlobalIndex = 0x03,
    /// Two-phase OCC transaction intent records: `[0x04 || tx_id]`.
    TransactionIntent = 0x04,
}

/// Numeric internal table surrogate primary key (`critical-rules.md` Entity Identity & Typing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TablePk(pub u64);

/// Scalar key types supported by DynamoDB partition keys and sort keys (`S`, `N`, `B`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyScalar {
    /// UTF-8 string key (`S`).
    String(String),
    /// Exact decimal numeric string key (`N`), up to 38 digits of precision.
    Number(String),
    /// Arbitrary byte-sequence key (`B`).
    Binary(Vec<u8>),
}

const TAG_STRING: u8 = 0x10;
const TAG_NUMBER: u8 = 0x20;
const TAG_BINARY: u8 = 0x30;

const NUM_NEG: u8 = 0x7F;
const NUM_ZERO: u8 = 0x80;
const NUM_POS: u8 = 0x81;

/// Canonical parsed representation of a DynamoDB decimal number (`0.d_1...d_k * 10^exponent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalDecimal {
    /// `-1` for negative, `0` for zero, `+1` for positive.
    pub sign: i8,
    /// Base-10 exponent such that value = `sign * 0.<digits> * 10^exponent`.
    pub exponent: i32,
    /// Normalized significant base-10 digits (`0..=9`), with no leading or trailing zeros.
    pub digits: Vec<u8>,
}

impl CanonicalDecimal {
    /// Parses a DynamoDB decimal string (including signs, decimal points, and `e`/`E`
    /// exponents) into normalized scientific form. Rejects NaN, Infinity, or malformed text.
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(WideColumnError::Validation {
                message: "empty numeric key".to_string(),
            });
        }
        let (negative, rest) = if let Some(r) = s.strip_prefix('-') {
            (true, r)
        } else if let Some(r) = s.strip_prefix('+') {
            (false, r)
        } else {
            (false, s)
        };

        let (mantissa_str, exp_part): (&str, i64) = match rest.find(['e', 'E']) {
            Some(idx) => {
                let exp =
                    rest[idx + 1..]
                        .parse::<i64>()
                        .map_err(|_| WideColumnError::Validation {
                            message: format!("invalid exponent in number {raw:?}"),
                        })?;
                (&rest[..idx], exp)
            }
            None => (rest, 0),
        };

        let (int_str, frac_str) = match mantissa_str.split_once('.') {
            Some((i, f)) => {
                if f.contains('.') {
                    return Err(WideColumnError::Validation {
                        message: format!("multiple decimal points in number {raw:?}"),
                    });
                }
                (i, f)
            }
            None => (mantissa_str, ""),
        };

        if int_str.is_empty() && frac_str.is_empty() {
            return Err(WideColumnError::Validation {
                message: format!("no digits in number {raw:?}"),
            });
        }

        let mut all_digits = Vec::with_capacity(int_str.len() + frac_str.len());
        for b in int_str.bytes().chain(frac_str.bytes()) {
            if !b.is_ascii_digit() {
                return Err(WideColumnError::Validation {
                    message: format!("invalid digit in number {raw:?}"),
                });
            }
            all_digits.push(b - b'0');
        }

        let first_nonzero = all_digits.iter().position(|&d| d != 0);
        let Some(first_nz) = first_nonzero else {
            return Ok(Self {
                sign: 0,
                exponent: 0,
                digits: Vec::new(),
            });
        };

        let last_nz = all_digits.iter().rposition(|&d| d != 0).unwrap_or(first_nz);
        let digits = all_digits[first_nz..=last_nz].to_vec();

        // Position of decimal point in `all_digits` is `int_str.len()`.
        // Value = 0.<digits> * 10^(int_str.len() - first_nz + exp_part).
        let int_len = i64::try_from(int_str.len()).map_err(|_| WideColumnError::Validation {
            message: format!("number too long: {raw:?}"),
        })?;
        let first_nz_i64 = i64::try_from(first_nz).map_err(|_| WideColumnError::Validation {
            message: format!("number too long: {raw:?}"),
        })?;
        let exp64 = int_len
            .saturating_sub(first_nz_i64)
            .saturating_add(exp_part);
        let exponent = i32::try_from(exp64).map_err(|_| WideColumnError::Validation {
            message: format!("exponent out of range in number {raw:?}"),
        })?;

        Ok(Self {
            sign: if negative { -1 } else { 1 },
            exponent,
            digits,
        })
    }

    /// Formats the canonical decimal back into a normalized string representation.
    #[must_use]
    pub fn to_canonical_string(&self) -> String {
        if self.sign == 0 || self.digits.is_empty() {
            return "0".to_string();
        }
        let mut out = String::new();
        if self.sign < 0 {
            out.push('-');
        }
        let exp = self.exponent;
        let len = i32::try_from(self.digits.len()).unwrap_or(i32::MAX);
        if exp > 0 && exp <= 20 {
            let exp_usize = usize::try_from(exp).unwrap_or(0);
            if exp >= len {
                for &d in &self.digits {
                    out.push(char::from(b'0' + d));
                }
                for _ in 0..(exp_usize.saturating_sub(self.digits.len())) {
                    out.push('0');
                }
            } else {
                for &d in &self.digits[..exp_usize] {
                    out.push(char::from(b'0' + d));
                }
                out.push('.');
                for &d in &self.digits[exp_usize..] {
                    out.push(char::from(b'0' + d));
                }
            }
        } else if (-6..=0).contains(&exp) {
            out.push_str("0.");
            let zeros = usize::try_from(-exp).unwrap_or(0);
            for _ in 0..zeros {
                out.push('0');
            }
            for &d in &self.digits {
                out.push(char::from(b'0' + d));
            }
        } else {
            out.push(char::from(b'0' + self.digits[0]));
            if self.digits.len() > 1 {
                out.push('.');
                for &d in &self.digits[1..] {
                    out.push(char::from(b'0' + d));
                }
            }
            out.push('E');
            out.push_str(&(exp - 1).to_string());
        }
        out
    }

    /// Compares two canonical decimals numerically.
    #[must_use]
    pub fn cmp_numeric(&self, other: &Self) -> Ordering {
        match self.sign.cmp(&other.sign) {
            Ordering::Equal => {}
            ord => return ord,
        }
        if self.sign == 0 {
            return Ordering::Equal;
        }
        let mag_ord = match self.exponent.cmp(&other.exponent) {
            Ordering::Equal => self.digits.cmp(&other.digits),
            ord => ord,
        };
        if self.sign > 0 {
            mag_ord
        } else {
            mag_ord.reverse()
        }
    }
}

impl Ord for CanonicalDecimal {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cmp_numeric(other)
    }
}

impl PartialOrd for CanonicalDecimal {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl KeyScalar {
    /// Creates a [`KeyScalar::Number`] from a finite `f64`, rejecting NaN and Infinity.
    pub fn from_f64(value: f64) -> Result<Self> {
        if !value.is_finite() {
            return Err(WideColumnError::Validation {
                message: format!("non-finite float {value} cannot be encoded as DynamoDB Number"),
            });
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        Ok(Self::Number(normalized.to_string()))
    }

    /// Compares two scalars of the same DynamoDB key type using DynamoDB sort-key order.
    pub fn cmp_same_type(&self, other: &Self) -> Result<Ordering> {
        match (self, other) {
            (Self::String(a), Self::String(b)) => Ok(a.as_bytes().cmp(b.as_bytes())),
            (Self::Binary(a), Self::Binary(b)) => Ok(a.cmp(b)),
            (Self::Number(a), Self::Number(b)) => {
                let da = CanonicalDecimal::parse(a)?;
                let db = CanonicalDecimal::parse(b)?;
                Ok(da.cmp_numeric(&db))
            }
            _ => Err(WideColumnError::Validation {
                message: "cannot compare KeyScalar values of different types".to_string(),
            }),
        }
    }
}

/// Decoded primary key components extracted from an encoded LSM row key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPrimaryKey {
    /// Numeric internal table primary key.
    pub table_pk: TablePk,
    /// Decoded partition key scalar.
    pub partition_key: KeyScalar,
    /// Optional decoded sort key scalar.
    pub sort_key: Option<KeyScalar>,
}

/// Stateless order-preserving composite key encoder/decoder for `SlateDB`.
pub struct KeyCodec;

impl KeyCodec {
    /// Encodes a primary table row key `(TablePk, PartitionKey, Option<SortKey>)`
    /// into a byte-lexicographically ordered key.
    pub fn encode_primary_key(
        table_pk: TablePk,
        partition_key: &KeyScalar,
        sort_key: Option<&KeyScalar>,
    ) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(64);
        buf.push(KeyNamespace::PrimaryItem as u8);
        buf.extend_from_slice(&table_pk.0.to_be_bytes());
        Self::encode_scalar(partition_key, &mut buf)?;
        if let Some(sk) = sort_key {
            buf.push(0x01);
            Self::encode_scalar(sk, &mut buf)?;
        } else {
            buf.push(0x00);
        }
        Ok(buf)
    }

    /// Encodes the inclusive start prefix for scanning all sort keys under `(table_pk, partition_key)`.
    pub fn encode_partition_prefix(
        table_pk: TablePk,
        partition_key: &KeyScalar,
    ) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(48);
        buf.push(KeyNamespace::PrimaryItem as u8);
        buf.extend_from_slice(&table_pk.0.to_be_bytes());
        Self::encode_scalar(partition_key, &mut buf)?;
        Ok(buf)
    }

    /// Encodes the inclusive start prefix for scanning all items belonging to `table_pk`.
    #[must_use]
    pub fn encode_table_prefix(table_pk: TablePk) -> Vec<u8> {
        let mut buf = Vec::with_capacity(9);
        buf.push(KeyNamespace::PrimaryItem as u8);
        buf.extend_from_slice(&table_pk.0.to_be_bytes());
        buf
    }

    /// Encodes an index row key (LSI or GSI) preserving sort-key order inside the index partition.
    pub fn encode_index_key(
        namespace: KeyNamespace,
        table_pk: TablePk,
        index_id: u16,
        index_pk: &KeyScalar,
        index_sk: Option<&KeyScalar>,
        base_pk: &KeyScalar,
        base_sk: Option<&KeyScalar>,
    ) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(96);
        buf.push(namespace as u8);
        buf.extend_from_slice(&table_pk.0.to_be_bytes());
        buf.extend_from_slice(&index_id.to_be_bytes());
        Self::encode_scalar(index_pk, &mut buf)?;
        if let Some(sk) = index_sk {
            buf.push(0x01);
            Self::encode_scalar(sk, &mut buf)?;
        } else {
            buf.push(0x00);
        }
        Self::encode_scalar(base_pk, &mut buf)?;
        if let Some(bsk) = base_sk {
            buf.push(0x01);
            Self::encode_scalar(bsk, &mut buf)?;
        } else {
            buf.push(0x00);
        }
        Ok(buf)
    }

    /// Encodes the scan prefix for an index partition `(namespace, table_pk, index_id, index_pk)`.
    pub fn encode_index_partition_prefix(
        namespace: KeyNamespace,
        table_pk: TablePk,
        index_id: u16,
        index_pk: &KeyScalar,
    ) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(48);
        buf.push(namespace as u8);
        buf.extend_from_slice(&table_pk.0.to_be_bytes());
        buf.extend_from_slice(&index_id.to_be_bytes());
        Self::encode_scalar(index_pk, &mut buf)?;
        Ok(buf)
    }

    /// Encodes an index scan prefix bounded by a specific `index_sk` value (for range queries).
    pub fn encode_index_sort_key_prefix(
        namespace: KeyNamespace,
        table_pk: TablePk,
        index_id: u16,
        index_pk: &KeyScalar,
        index_sk: &KeyScalar,
    ) -> Result<Vec<u8>> {
        let mut buf = Self::encode_index_partition_prefix(namespace, table_pk, index_id, index_pk)?;
        buf.push(0x01);
        Self::encode_scalar(index_sk, &mut buf)?;
        Ok(buf)
    }

    /// Encodes the scan prefix covering all rows of a given secondary index.
    #[must_use]
    pub fn encode_index_table_prefix(
        namespace: KeyNamespace,
        table_pk: TablePk,
        index_id: u16,
    ) -> Vec<u8> {
        let mut buf = Vec::with_capacity(11);
        buf.push(namespace as u8);
        buf.extend_from_slice(&table_pk.0.to_be_bytes());
        buf.extend_from_slice(&index_id.to_be_bytes());
        buf
    }

    /// Encodes an OCC two-phase transaction intent key.
    #[must_use]
    pub fn encode_tx_intent_key(tx_id: &str) -> Vec<u8> {
        let mut buf = Vec::with_capacity(1 + tx_id.len());
        buf.push(KeyNamespace::TransactionIntent as u8);
        buf.extend_from_slice(tx_id.as_bytes());
        buf
    }

    /// Computes the exclusive lexicographical upper bound for any byte prefix
    /// (returns `None` only when every byte in `prefix` is `0xFF`).
    #[must_use]
    pub fn prefix_exclusive_end(prefix: &[u8]) -> Option<Vec<u8>> {
        let mut end = prefix.to_vec();
        while let Some(last) = end.last_mut() {
            if *last < 0xFF {
                *last += 1;
                return Some(end);
            }
            end.pop();
        }
        None
    }

    /// Decodes a previously encoded primary table row key back into `(TablePk, PK, Option<SK>)`.
    pub fn decode_primary_key(bytes: &[u8]) -> Result<DecodedPrimaryKey> {
        if bytes.len() < 10 {
            return Err(WideColumnError::Validation {
                message: "encoded primary key too short".to_string(),
            });
        }
        if bytes[0] != KeyNamespace::PrimaryItem as u8 {
            return Err(WideColumnError::Validation {
                message: format!("unexpected key namespace byte 0x{:02x}", bytes[0]),
            });
        }
        let mut pk_bytes = [0u8; 8];
        pk_bytes.copy_from_slice(&bytes[1..9]);
        let table_pk = TablePk(u64::from_be_bytes(pk_bytes));
        let mut cursor = 9usize;
        let partition_key = Self::decode_scalar(bytes, &mut cursor)?;
        if cursor >= bytes.len() {
            return Err(WideColumnError::Validation {
                message: "missing sort-key presence marker".to_string(),
            });
        }
        let has_sk = bytes[cursor];
        cursor += 1;
        let sort_key = match has_sk {
            0x00 => None,
            0x01 => Some(Self::decode_scalar(bytes, &mut cursor)?),
            other => {
                return Err(WideColumnError::Validation {
                    message: format!("invalid sort-key presence marker 0x{other:02x}"),
                });
            }
        };
        if cursor != bytes.len() {
            return Err(WideColumnError::Validation {
                message: "trailing bytes after encoded primary key".to_string(),
            });
        }
        Ok(DecodedPrimaryKey {
            table_pk,
            partition_key,
            sort_key,
        })
    }

    /// Appends an order-preserving, self-delimiting encoding of `scalar` to `out`.
    pub fn encode_scalar(scalar: &KeyScalar, out: &mut Vec<u8>) -> Result<()> {
        match scalar {
            KeyScalar::String(s) => {
                out.push(TAG_STRING);
                encode_escaped_bytes(s.as_bytes(), out);
                Ok(())
            }
            KeyScalar::Binary(b) => {
                out.push(TAG_BINARY);
                encode_escaped_bytes(b, out);
                Ok(())
            }
            KeyScalar::Number(raw) => {
                let dec = CanonicalDecimal::parse(raw)?;
                out.push(TAG_NUMBER);
                encode_decimal(&dec, out);
                Ok(())
            }
        }
    }

    /// Encodes an `f64` using IEEE-754 sign-flipped big-endian bytes so byte order
    /// matches IEEE numeric order across negatives, zero, and positives.
    pub fn encode_f64_order_preserving(value: f64) -> Result<[u8; 8]> {
        if value.is_nan() {
            return Err(WideColumnError::Validation {
                message: "NaN cannot be encoded in order-preserving f64 key".to_string(),
            });
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        let bits = normalized.to_bits();
        let ordered = if (bits >> 63) != 0 {
            !bits
        } else {
            bits ^ (1u64 << 63)
        };
        Ok(ordered.to_be_bytes())
    }

    /// Decodes a single self-delimiting scalar starting at `*cursor`, advancing `*cursor`.
    pub fn decode_scalar(bytes: &[u8], cursor: &mut usize) -> Result<KeyScalar> {
        if *cursor >= bytes.len() {
            return Err(WideColumnError::Validation {
                message: "unexpected EOF while decoding KeyScalar tag".to_string(),
            });
        }
        let tag = bytes[*cursor];
        *cursor += 1;
        match tag {
            TAG_STRING => {
                let raw = decode_escaped_bytes(bytes, cursor)?;
                let s = String::from_utf8(raw).map_err(|e| WideColumnError::Validation {
                    message: format!("invalid UTF-8 in decoded string key: {e}"),
                })?;
                Ok(KeyScalar::String(s))
            }
            TAG_BINARY => {
                let raw = decode_escaped_bytes(bytes, cursor)?;
                Ok(KeyScalar::Binary(raw))
            }
            TAG_NUMBER => {
                let dec = decode_decimal(bytes, cursor)?;
                Ok(KeyScalar::Number(dec.to_canonical_string()))
            }
            other => Err(WideColumnError::Validation {
                message: format!("unknown KeyScalar type tag 0x{other:02x}"),
            }),
        }
    }
}

/// Escapes `0x00 -> [0x00, 0xFF]` and terminates with `[0x00, 0x00]`, preserving
/// exact byte-lexicographical ordering across arbitrary variable-length inputs.
fn encode_escaped_bytes(raw: &[u8], out: &mut Vec<u8>) {
    for &b in raw {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    out.push(0x00);
    out.push(0x00);
}

fn decode_escaped_bytes(bytes: &[u8], cursor: &mut usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while *cursor < bytes.len() {
        let b = bytes[*cursor];
        *cursor += 1;
        if b == 0x00 {
            if *cursor >= bytes.len() {
                return Err(WideColumnError::Validation {
                    message: "truncated escape sequence in encoded key".to_string(),
                });
            }
            let next = bytes[*cursor];
            *cursor += 1;
            match next {
                0x00 => return Ok(out),
                0xFF => out.push(0x00),
                other => {
                    return Err(WideColumnError::Validation {
                        message: format!("invalid escape byte 0x{other:02x}"),
                    });
                }
            }
        } else {
            out.push(b);
        }
    }
    Err(WideColumnError::Validation {
        message: "unterminated escaped byte sequence".to_string(),
    })
}

fn encode_decimal(dec: &CanonicalDecimal, out: &mut Vec<u8>) {
    if dec.sign == 0 {
        out.push(NUM_ZERO);
        return;
    }
    let biased_exp = (dec.exponent as u32) ^ 0x8000_0000;
    if dec.sign > 0 {
        out.push(NUM_POS);
        out.extend_from_slice(&biased_exp.to_be_bytes());
        for &d in &dec.digits {
            out.push(d + 1);
        }
        out.push(0x00);
    } else {
        out.push(NUM_NEG);
        out.extend_from_slice(&(!biased_exp).to_be_bytes());
        for &d in &dec.digits {
            out.push(!(d + 1));
        }
        out.push(0xFF);
    }
}

fn decode_decimal(bytes: &[u8], cursor: &mut usize) -> Result<CanonicalDecimal> {
    if *cursor >= bytes.len() {
        return Err(WideColumnError::Validation {
            message: "unexpected EOF while decoding decimal sign".to_string(),
        });
    }
    let marker = bytes[*cursor];
    *cursor += 1;
    match marker {
        NUM_ZERO => Ok(CanonicalDecimal {
            sign: 0,
            exponent: 0,
            digits: Vec::new(),
        }),
        NUM_POS => {
            if *cursor + 4 > bytes.len() {
                return Err(WideColumnError::Validation {
                    message: "truncated positive decimal exponent".to_string(),
                });
            }
            let mut exp_bytes = [0u8; 4];
            exp_bytes.copy_from_slice(&bytes[*cursor..*cursor + 4]);
            *cursor += 4;
            let exponent = (u32::from_be_bytes(exp_bytes) ^ 0x8000_0000) as i32;
            let mut digits = Vec::new();
            while *cursor < bytes.len() {
                let b = bytes[*cursor];
                *cursor += 1;
                if b == 0x00 {
                    return Ok(CanonicalDecimal {
                        sign: 1,
                        exponent,
                        digits,
                    });
                }
                if !(1..=10).contains(&b) {
                    return Err(WideColumnError::Validation {
                        message: format!("invalid positive decimal digit byte 0x{b:02x}"),
                    });
                }
                digits.push(b - 1);
            }
            Err(WideColumnError::Validation {
                message: "unterminated positive decimal mantissa".to_string(),
            })
        }
        NUM_NEG => {
            if *cursor + 4 > bytes.len() {
                return Err(WideColumnError::Validation {
                    message: "truncated negative decimal exponent".to_string(),
                });
            }
            let mut exp_bytes = [0u8; 4];
            exp_bytes.copy_from_slice(&bytes[*cursor..*cursor + 4]);
            *cursor += 4;
            let raw_exp = !u32::from_be_bytes(exp_bytes);
            let exponent = (raw_exp ^ 0x8000_0000) as i32;
            let mut digits = Vec::new();
            while *cursor < bytes.len() {
                let b = bytes[*cursor];
                *cursor += 1;
                if b == 0xFF {
                    return Ok(CanonicalDecimal {
                        sign: -1,
                        exponent,
                        digits,
                    });
                }
                let inv = !b;
                if !(1..=10).contains(&inv) {
                    return Err(WideColumnError::Validation {
                        message: format!("invalid negative decimal digit byte 0x{b:02x}"),
                    });
                }
                digits.push(inv - 1);
            }
            Err(WideColumnError::Validation {
                message: "unterminated negative decimal mantissa".to_string(),
            })
        }
        other => Err(WideColumnError::Validation {
            message: format!("invalid decimal sign marker 0x{other:02x}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_decimal_formatting_and_error_paths() {
        for raw in [
            "0",
            "-0.00",
            "+42",
            "12345678901234567890123456",
            "0.000001",
            "0.000000001",
            "-0.000001",
            "-1.23e-10",
            "1e25",
            "1000",
        ] {
            let d = CanonicalDecimal::parse(raw).expect("parse");
            let formatted = d.to_canonical_string();
            let reparsed = CanonicalDecimal::parse(&formatted).expect("reparse");
            assert_eq!(d.cmp_numeric(&reparsed), Ordering::Equal);
            assert_eq!(d.partial_cmp(&reparsed), Some(Ordering::Equal));
        }

        for bad in ["", "   ", ".", "1.2.3", "1eabc", "12a", "NaN", "inf", "+"] {
            assert!(
                CanonicalDecimal::parse(bad).is_err(),
                "expected error for {bad:?}"
            );
        }

        // KeyScalar::cmp_same_type across all types and mismatches.
        assert_eq!(
            KeyScalar::String("a".into())
                .cmp_same_type(&KeyScalar::String("b".into()))
                .expect("s"),
            Ordering::Less
        );
        assert_eq!(
            KeyScalar::Binary(vec![1])
                .cmp_same_type(&KeyScalar::Binary(vec![2]))
                .expect("b"),
            Ordering::Less
        );
        assert_eq!(
            KeyScalar::Number("1".into())
                .cmp_same_type(&KeyScalar::Number("1.0".into()))
                .expect("n"),
            Ordering::Equal
        );
        assert!(KeyScalar::String("a".into())
            .cmp_same_type(&KeyScalar::Number("1".into()))
            .is_err());
    }

    #[test]
    fn key_codec_decode_rejects_corrupted_buffers_and_roundtrips_no_sort_key() {
        let pk_only =
            KeyCodec::encode_primary_key(TablePk(9), &KeyScalar::Number("0".into()), None)
                .expect("encode pk only");
        let dec = KeyCodec::decode_primary_key(&pk_only).expect("decode pk only");
        assert_eq!(dec.table_pk, TablePk(9));
        assert_eq!(dec.partition_key, KeyScalar::Number("0".into()));
        assert_eq!(dec.sort_key, None);

        // Trailing bytes rejected.
        let mut with_trailing = pk_only.clone();
        with_trailing.push(0xAA);
        assert!(KeyCodec::decode_primary_key(&with_trailing).is_err());

        // Short key / wrong namespace / bad sort-key marker / bad scalar tags.
        assert!(KeyCodec::decode_primary_key(&[0x01, 0x00]).is_err());
        let mut bad_ns = pk_only.clone();
        bad_ns[0] = 0x99;
        assert!(KeyCodec::decode_primary_key(&bad_ns).is_err());

        let mut bad_sk_marker = pk_only.clone();
        *bad_sk_marker.last_mut().expect("last") = 0x09;
        assert!(KeyCodec::decode_primary_key(&bad_sk_marker).is_err());

        let mut missing_sk_marker = pk_only.clone();
        missing_sk_marker.pop();
        assert!(KeyCodec::decode_primary_key(&missing_sk_marker).is_err());

        // Corrupted scalar decodings.
        for buf in [
            vec![],
            vec![0x99],
            vec![TAG_STRING, 0xFF, 0xFE, 0x00, 0x00], // invalid UTF-8
            vec![TAG_STRING, b'a', 0x00],             // truncated escape
            vec![TAG_STRING, b'a', 0x00, 0x05],       // invalid escape
            vec![TAG_STRING, b'a'],                   // unterminated
            vec![TAG_NUMBER],                         // missing sign
            vec![TAG_NUMBER, 0x55],                   // invalid sign
            vec![TAG_NUMBER, NUM_POS, 0x00],          // truncated pos exp
            vec![TAG_NUMBER, NUM_POS, 0, 0, 0, 1, 99, 0], // bad pos digit
            vec![TAG_NUMBER, NUM_POS, 0, 0, 0, 1, 2], // unterminated pos
            vec![TAG_NUMBER, NUM_NEG, 0x00],          // truncated neg exp
            vec![TAG_NUMBER, NUM_NEG, 0, 0, 0, 1, 10, 0xFF], // bad neg digit
            vec![TAG_NUMBER, NUM_NEG, 0, 0, 0, 1, 250], // unterminated neg
        ] {
            let mut cur = 0;
            assert!(
                KeyCodec::decode_scalar(&buf, &mut cur).is_err(),
                "expected decode_scalar err for {buf:?}"
            );
        }

        // Tx intent key helper.
        let txk = KeyCodec::encode_tx_intent_key("tx-1");
        assert_eq!(txk[0], KeyNamespace::TransactionIntent as u8);
    }
}
