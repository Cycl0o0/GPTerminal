//! JSON that keeps object keys in the order they were written.
//!
//! A tool call goes back to the API as a `tool_use` block whose `input` is
//! the object the model produced. `serde_json::Value` would sort its keys,
//! and the model would read back a call it did not write that way.
//!
//! The value is kept, not the text. Whitespace and escapes are normalised,
//! and a number is read as a 64-bit integer or a double: `1e2` goes back as
//! `100.0`, and an integer outside the 64-bit range loses its low digits.
//! The official TypeScript SDK keeps less (every number is a double), so the
//! API cannot depend on more. What it does compare, when thinking blocks
//! come back, is one request with the next, and the same stored text gives
//! the same input every time.

use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, Serializer};

#[derive(Debug, Clone, PartialEq)]
pub(super) enum OrderedJson {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<OrderedJson>),
    Object(Vec<(String, OrderedJson)>),
}

impl OrderedJson {
    /// The arguments of a tool call as the `input` object the API requires.
    /// Text that is not a JSON object (a call cut off by the output limit,
    /// or one the model wrote wrongly) becomes an empty object: the call
    /// still has to be replayed for its result to be accepted, and the
    /// result is where the model reads what went wrong.
    pub(super) fn object_from(arguments: &str) -> OrderedJson {
        match serde_json::from_str(arguments) {
            Ok(object @ OrderedJson::Object(_)) => object,
            _ => OrderedJson::Object(Vec::new()),
        }
    }

    pub(super) fn is_empty_object(&self) -> bool {
        matches!(self, OrderedJson::Object(entries) if entries.is_empty())
    }
}

impl Serialize for OrderedJson {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            OrderedJson::Null => serializer.serialize_unit(),
            OrderedJson::Bool(value) => serializer.serialize_bool(*value),
            OrderedJson::Number(number) => number.serialize(serializer),
            OrderedJson::String(text) => serializer.serialize_str(text),
            OrderedJson::Array(items) => serializer.collect_seq(items),
            OrderedJson::Object(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (key, value) in entries {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct JsonVisitor;

        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = OrderedJson;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON value")
            }

            fn visit_unit<E>(self) -> Result<OrderedJson, E> {
                Ok(OrderedJson::Null)
            }

            fn visit_bool<E>(self, value: bool) -> Result<OrderedJson, E> {
                Ok(OrderedJson::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<OrderedJson, E> {
                Ok(OrderedJson::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<OrderedJson, E> {
                Ok(OrderedJson::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<OrderedJson, E> {
                // JSON text cannot spell a number that is not finite.
                Ok(serde_json::Number::from_f64(value)
                    .map_or(OrderedJson::Null, OrderedJson::Number))
            }

            fn visit_str<E>(self, text: &str) -> Result<OrderedJson, E> {
                Ok(OrderedJson::String(text.to_owned()))
            }

            fn visit_string<E>(self, text: String) -> Result<OrderedJson, E> {
                Ok(OrderedJson::String(text))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<OrderedJson, A::Error> {
                let mut items = Vec::new();
                while let Some(item) = seq.next_element()? {
                    items.push(item);
                }
                Ok(OrderedJson::Array(items))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OrderedJson, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(OrderedJson::Object(entries))
            }
        }

        deserializer.deserialize_any(JsonVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) -> String {
        serde_json::to_string(&OrderedJson::object_from(text)).unwrap()
    }

    #[test]
    fn keys_keep_the_order_the_model_wrote_them_in() {
        let arguments = r#"{"path":"b.txt","content":"x","append":false,"lines":[3,1,2],"meta":{"z":null,"a":1.5}}"#;
        assert_eq!(round_trip(arguments), arguments);
    }

    #[test]
    fn whitespace_and_escapes_do_not_change_the_value() {
        assert_eq!(
            round_trip("{ \"q\" : \"caf\\u00e9 \\/ \\\"x\\\"\",\n \"n\" : -7 }"),
            r#"{"q":"café / \"x\"","n":-7}"#
        );
    }

    #[test]
    fn numbers_keep_their_value_within_64_bits_and_double_precision() {
        let exact = r#"{"max":18446744073709551615,"min":-9223372036854775808,"ratio":0.1,"tiny":1e-7,"whole":1.0}"#;
        assert_eq!(round_trip(exact), exact);
        assert_eq!(
            round_trip(r#"{"e":1e2,"big":123456789012345678901234567890}"#),
            r#"{"e":100.0,"big":1.2345678901234568e+29}"#
        );
    }

    #[test]
    fn anything_but_an_object_becomes_an_empty_object() {
        for arguments in [
            "",
            "   ",
            "{\"path\": \"a",
            "[1,2]",
            "\"text\"",
            "null",
            "7",
        ] {
            assert_eq!(round_trip(arguments), "{}", "{arguments:?}");
        }
    }

    #[test]
    fn only_an_object_without_keys_is_empty() {
        assert!(OrderedJson::object_from("{}").is_empty_object());
        assert!(!OrderedJson::object_from(r#"{"a":1}"#).is_empty_object());
        assert!(!OrderedJson::Array(Vec::new()).is_empty_object());
    }
}
