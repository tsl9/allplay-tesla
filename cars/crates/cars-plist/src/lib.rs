// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/airplay/CarPlayMediaEngine.kt, com/shilapi/xcertplay/airplay/BplistCodec.kt).

pub mod bplist;

pub type Dict = indexmap::IndexMap<String, Value>;

#[derive(Debug, thiserror::Error)]
pub enum PlistError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Unsupported(String),
}

/// A plist value. The binary decoder rejects the null marker.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    /// Decode keeps the raw 64 bits; negative values encode as a real, as BplistCodec does.
    Int(i64),
    /// Kotlin BigInteger: unsigned values above i64::MAX.
    UInt(u64),
    Real(f64),
    /// Seconds since 2001-01-01 UTC.
    Date(f64),
    Data(Vec<u8>),
    String(String),
    Array(Vec<Value>),
    Dict(Dict),
}

impl Value {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    /// Kotlin `(value as? Number)?.toLong()`: unsigned values wrap, reals truncate toward zero.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            Value::UInt(value) => Some(*value as i64),
            Value::Real(value) => Some(*value as i64),
            _ => None,
        }
    }

    /// The raw 64 bits of an integer; reals truncate toward zero.
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Int(value) => Some(*value as u64),
            Value::UInt(value) => Some(*value),
            Value::Real(value) => Some(*value as i64 as u64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(value) => Some(*value as f64),
            Value::UInt(value) => Some(*value as f64),
            Value::Real(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Value::Data(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            Value::Dict(value) => Some(value),
            _ => None,
        }
    }

    /// The entry for `key` when this is a dictionary.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.as_dict()?.get(key)
    }

    /// Port of unsignedPlistDecimal: an integer read as unsigned, in decimal.
    pub fn unsigned_decimal(&self) -> Option<String> {
        match self {
            Value::Int(value) => Some((*value as u64).to_string()),
            Value::UInt(value) => Some(value.to_string()),
            Value::Real(value) => Some((*value as i64 as u64).to_string()),
            _ => None,
        }
    }

    /// Port of unsignedPlistInteger: a negative integer becomes its unsigned value, absence becomes 0.
    pub fn unsigned_integer(value: Option<&Value>) -> Value {
        match value {
            Some(Value::Int(raw)) if *raw < 0 => Value::UInt(*raw as u64),
            Some(other) => other.clone(),
            None => Value::Int(0),
        }
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Value::Bool(value)
    }
}

macro_rules! from_signed {
    ($($t:ty),*) => {$(
        impl From<$t> for Value {
            fn from(value: $t) -> Self {
                Value::Int(i64::from(value))
            }
        }
    )*};
}

from_signed!(i8, i16, i32, i64, u8, u16, u32);

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        match i64::try_from(value) {
            Ok(signed) => Value::Int(signed),
            Err(_) => Value::UInt(value),
        }
    }
}

impl From<usize> for Value {
    fn from(value: usize) -> Self {
        Value::from(value as u64)
    }
}

impl From<f32> for Value {
    fn from(value: f32) -> Self {
        Value::Real(f64::from(value))
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Value::Real(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Value::String(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Value::String(value)
    }
}

impl From<&String> for Value {
    fn from(value: &String) -> Self {
        Value::String(value.clone())
    }
}

impl From<Vec<u8>> for Value {
    fn from(value: Vec<u8>) -> Self {
        Value::Data(value)
    }
}

impl From<&[u8]> for Value {
    fn from(value: &[u8]) -> Self {
        Value::Data(value.to_vec())
    }
}

impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Value::Array(value)
    }
}

impl From<Dict> for Value {
    fn from(value: Dict) -> Self {
        Value::Dict(value)
    }
}

/// An insertion-ordered [`Dict`], like Kotlin's `linkedMapOf`:
/// `dict! { "type" => "setNightMode", "params" => dict! { "nightMode" => true } }`.
#[macro_export]
macro_rules! dict {
    () => {
        $crate::Dict::new()
    };
    ($($key:expr => $value:expr),+ $(,)?) => {{
        let mut dict = $crate::Dict::new();
        $(dict.insert(::std::string::String::from($key), $crate::Value::from($value));)+
        dict
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dict_macro_keeps_insertion_order_and_nests() {
        let command = dict! {
            "type" => "setNightMode",
            "params" => dict! { "nightMode" => true },
            "count" => 3,
        };
        let keys: Vec<&str> = command.keys().map(String::as_str).collect();
        assert_eq!(keys, ["type", "params", "count"]);
        assert_eq!(command["type"].as_str(), Some("setNightMode"));
        assert_eq!(command["params"].get("nightMode").and_then(Value::as_bool), Some(true));
        assert_eq!(command["count"].as_i64(), Some(3));
        assert!(dict! {}.is_empty());
    }

    #[test]
    fn numeric_accessors_follow_kotlin_number_conversions() {
        assert_eq!(Value::Int(-1).as_u64(), Some(u64::MAX));
        assert_eq!(Value::UInt(u64::MAX).as_i64(), Some(-1));
        assert_eq!(Value::Real(2.9).as_i64(), Some(2));
        assert_eq!(Value::Int(4).as_f64(), Some(4.0));
        assert_eq!(Value::Bool(true).as_i64(), None);
        assert_eq!(Value::Date(1.0).as_f64(), None);
        assert_eq!(Value::from(u64::MAX), Value::UInt(u64::MAX));
        assert_eq!(Value::from(7u64), Value::Int(7));
    }

    #[test]
    fn unsigned_decimal_reads_integers_as_unsigned() {
        assert_eq!(
            Value::Int(-1).unsigned_decimal().as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(Value::Int(42).unsigned_decimal().as_deref(), Some("42"));
        assert_eq!(
            Value::UInt(u64::MAX).unsigned_decimal().as_deref(),
            Some("18446744073709551615")
        );
        assert_eq!(Value::String("1".into()).unsigned_decimal(), None);
    }

    #[test]
    fn unsigned_integer_promotes_negative_values() {
        assert_eq!(
            Value::unsigned_integer(Some(&Value::Int(-2))),
            Value::UInt(u64::MAX - 1)
        );
        assert_eq!(Value::unsigned_integer(Some(&Value::Int(5))), Value::Int(5));
        assert_eq!(Value::unsigned_integer(Some(&Value::from("x"))), Value::from("x"));
        assert_eq!(Value::unsigned_integer(None), Value::Int(0));
    }
}
