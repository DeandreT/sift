use std::borrow::Cow;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

/// AMQP application-property values, independent of the transport library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PropertyValue {
    String(String),
    Bool(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Ubyte(u8),
    Ushort(u16),
    Uint(u32),
    Ulong(u64),
    /// IEEE 754 bits preserve signed zero and every NaN payload through JSON.
    Float(u32),
    Double(u64),
    Decimal32([u8; 4]),
    Decimal64([u8; 8]),
    Decimal128([u8; 16]),
    Char(char),
    /// Unix milliseconds, including values outside the civil calendar range.
    Timestamp(i64),
    Uuid(uuid::Uuid),
    Binary(#[serde(with = "base64_bytes")] Vec<u8>),
    Symbol(String),
    Null,
    /// Nonstandard described application value. Keep its encoded representation
    /// for inspection/templates; composed sends must not recreate it as a scalar.
    Described(#[serde(with = "base64_bytes")] Vec<u8>),
}

impl From<String> for PropertyValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<&str> for PropertyValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}

impl PropertyValue {
    #[must_use]
    pub fn kind(&self) -> PropertyKind {
        use PropertyKind as Kind;
        match self {
            Self::String(_) => Kind::String,
            Self::Bool(_) => Kind::Bool,
            Self::Byte(_) => Kind::Byte,
            Self::Short(_) => Kind::Short,
            Self::Int(_) => Kind::Int,
            Self::Long(_) => Kind::Long,
            Self::Ubyte(_) => Kind::Ubyte,
            Self::Ushort(_) => Kind::Ushort,
            Self::Uint(_) => Kind::Uint,
            Self::Ulong(_) => Kind::Ulong,
            Self::Float(_) => Kind::Float,
            Self::Double(_) => Kind::Double,
            Self::Decimal32(_) => Kind::Decimal32,
            Self::Decimal64(_) => Kind::Decimal64,
            Self::Decimal128(_) => Kind::Decimal128,
            Self::Char(_) => Kind::Char,
            Self::Timestamp(_) => Kind::Timestamp,
            Self::Uuid(_) => Kind::Uuid,
            Self::Binary(_) => Kind::Binary,
            Self::Symbol(_) => Kind::Symbol,
            Self::Null => Kind::Null,
            Self::Described(_) => Kind::Described,
        }
    }

    /// Unadorned text for the composer and existing property searches.
    #[must_use]
    pub fn text(&self) -> Cow<'_, str> {
        Cow::Owned(match self {
            Self::String(value) | Self::Symbol(value) => return Cow::Borrowed(value),
            Self::Null => return Cow::Borrowed("null"),
            Self::Bool(value) => value.to_string(),
            Self::Byte(value) => value.to_string(),
            Self::Short(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Long(value) | Self::Timestamp(value) => value.to_string(),
            Self::Ubyte(value) => value.to_string(),
            Self::Ushort(value) => value.to_string(),
            Self::Uint(value) => value.to_string(),
            Self::Ulong(value) => value.to_string(),
            Self::Float(bits) => {
                let value = f32::from_bits(*bits);
                if value.is_nan() {
                    format!("0x{bits:08x}")
                } else {
                    value.to_string()
                }
            }
            Self::Double(bits) => {
                let value = f64::from_bits(*bits);
                if value.is_nan() {
                    format!("0x{bits:016x}")
                } else {
                    value.to_string()
                }
            }
            Self::Char(value) => value.to_string(),
            Self::Uuid(value) => value.to_string(),
            Self::Described(bytes) if bytes.is_empty() => {
                return Cow::Borrowed("(raw value unavailable)");
            }
            Self::Binary(bytes) | Self::Described(bytes) => STANDARD.encode(bytes),
            Self::Decimal32(bytes) => STANDARD.encode(bytes),
            Self::Decimal64(bytes) => STANDARD.encode(bytes),
            Self::Decimal128(bytes) => STANDARD.encode(bytes),
        })
    }

    /// Check large values before expanding them for a bounded preview or diff.
    #[must_use]
    pub fn stored_len(&self) -> usize {
        match self {
            Self::String(value) | Self::Symbol(value) => value.len(),
            Self::Binary(bytes) | Self::Described(bytes) => bytes.len(),
            _ => 0,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum PropertyKind {
    #[default]
    String,
    Bool,
    Byte,
    Short,
    Int,
    Long,
    Ubyte,
    Ushort,
    Uint,
    Ulong,
    Float,
    Double,
    Decimal32,
    Decimal64,
    Decimal128,
    Char,
    Timestamp,
    Uuid,
    Binary,
    Symbol,
    Null,
    Described,
}

impl PropertyKind {
    pub const EDITABLE: &[Self] = &[
        Self::String,
        Self::Bool,
        Self::Int,
        Self::Long,
        Self::Double,
        Self::Float,
        Self::Byte,
        Self::Short,
        Self::Ubyte,
        Self::Ushort,
        Self::Uint,
        Self::Ulong,
        Self::Binary,
        Self::Char,
        Self::Timestamp,
        Self::Uuid,
        Self::Symbol,
        Self::Null,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::String => "String",
            Self::Bool => "Boolean",
            Self::Byte => "Byte",
            Self::Short => "Short",
            Self::Int => "Int",
            Self::Long => "Long",
            Self::Ubyte => "Unsigned byte",
            Self::Ushort => "Unsigned short",
            Self::Uint => "Unsigned int",
            Self::Ulong => "Unsigned long",
            Self::Float => "Float",
            Self::Double => "Double",
            Self::Decimal32 => "Decimal32 (raw)",
            Self::Decimal64 => "Decimal64 (raw)",
            Self::Decimal128 => "Decimal128 (raw)",
            Self::Char => "Character",
            Self::Timestamp => "Timestamp (ms)",
            Self::Uuid => "UUID",
            Self::Binary => "Binary (base64)",
            Self::Symbol => "Symbol",
            Self::Null => "Null",
            Self::Described => "Described (unsupported)",
        }
    }

    /// Parse an explicitly selected type. Strings and characters retain whitespace.
    #[must_use]
    pub fn parse(self, input: &str) -> Option<PropertyValue> {
        use PropertyValue as Value;
        let text = input.trim();
        Some(match self {
            Self::String => Value::String(input.to_owned()),
            Self::Bool => Value::Bool(text.parse().ok()?),
            Self::Byte => Value::Byte(text.parse().ok()?),
            Self::Short => Value::Short(text.parse().ok()?),
            Self::Int => Value::Int(text.parse().ok()?),
            Self::Long => Value::Long(text.parse().ok()?),
            Self::Ubyte => Value::Ubyte(text.parse().ok()?),
            Self::Ushort => Value::Ushort(text.parse().ok()?),
            Self::Uint => Value::Uint(text.parse().ok()?),
            Self::Ulong => Value::Ulong(text.parse().ok()?),
            Self::Float => {
                let bits = if let Some(hex) = text.strip_prefix("0x") {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    let value = text.parse::<f32>().ok()?;
                    (!value.is_infinite() || explicit_infinity(text)).then_some(value.to_bits())?
                };
                Value::Float(bits)
            }
            Self::Double => {
                let bits = if let Some(hex) = text.strip_prefix("0x") {
                    u64::from_str_radix(hex, 16).ok()?
                } else {
                    let value = text.parse::<f64>().ok()?;
                    (!value.is_infinite() || explicit_infinity(text)).then_some(value.to_bits())?
                };
                Value::Double(bits)
            }
            Self::Char => Value::Char(input.parse().ok()?),
            Self::Timestamp => Value::Timestamp(text.parse().ok()?),
            Self::Uuid => Value::Uuid(text.parse().ok()?),
            Self::Binary => Value::Binary(STANDARD.decode(text).ok()?),
            Self::Symbol => Value::Symbol(input.to_owned()),
            Self::Null => Value::Null,
            Self::Decimal32 | Self::Decimal64 | Self::Decimal128 | Self::Described => {
                return None;
            }
        })
    }
}

fn explicit_infinity(text: &str) -> bool {
    let unsigned = text.trim_start_matches(['+', '-']);
    unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("infinity")
}

#[cfg(test)]
#[test]
fn float_overflow_requires_explicit_infinity() {
    assert!(PropertyKind::Float.parse("1e39").is_none());
    assert!(PropertyKind::Double.parse("-1e309").is_none());
    let float = PropertyValue::Float(f32::INFINITY.to_bits());
    let double = PropertyValue::Double(f64::NEG_INFINITY.to_bits());
    assert_eq!(float.kind().parse(&float.text()), Some(float));
    assert_eq!(double.kind().parse(&double.text()), Some(double));
}

mod base64_bytes {
    use super::*;
    use serde::{Deserializer, Serializer, de::Error as _};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}
