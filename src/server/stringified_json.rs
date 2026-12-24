/*
 * bevy-fairy-genesia - JSON sent as text
 *
 * An MCP client writes an argument whose schema has no `type` as a string: `{"a":1}` reaches the
 * server as "{\"a\":1}", and was forwarded to the game as that string. These helpers decode such a
 * string back into the object or array it spells, and give the open-ended fields a `type` so the
 * client sends JSON in the first place.
 *
 * Licensed under either of MIT (LICENSE-MIT) or Apache-2.0 (LICENSE-APACHE), at your option.
 */

use schemars::gen::SchemaGenerator;
use schemars::schema::{InstanceType, Schema, SchemaObject, SingleOrVec};
use serde::de::{DeserializeOwned, Deserializer, Error};
use serde::Deserialize;
use serde_json::Value;

/// A string holding a JSON object or array becomes that object or array; anything else is kept.
pub fn decode(value: Value) -> Value {
    match &value {
        Value::String(text) => match serde_json::from_str::<Value>(text.trim()) {
            Ok(parsed @ (Value::Object(_) | Value::Array(_))) => parsed,
            _ => value,
        },
        _ => value,
    }
}

/// `deserialize_with` for any field: decodes a stringified object or array, then reads `T` from it.
pub fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = decode(Value::deserialize(deserializer)?);
    T::deserialize(value).map_err(D::Error::custom)
}

fn typed(types: Vec<InstanceType>) -> Schema {
    Schema::Object(SchemaObject {
        instance_type: Some(SingleOrVec::Vec(types)),
        ..Default::default()
    })
}

/// `schema_with` for params that are a JSON object or nothing.
pub fn object_schema(_: &mut SchemaGenerator) -> Schema {
    typed(vec![InstanceType::Object, InstanceType::Null])
}

/// `schema_with` for a condition that is a string or an object.
pub fn string_or_object_schema(_: &mut SchemaGenerator) -> Schema {
    typed(vec![InstanceType::String, InstanceType::Object, InstanceType::Null])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_a_stringified_object_and_array() {
        assert_eq!(decode(json!("{\"a\":1}")), json!({"a": 1}));
        assert_eq!(decode(json!(" [1,2] ")), json!([1, 2]));
    }

    #[test]
    fn keeps_plain_strings_and_values() {
        assert_eq!(decode(json!("entity_exists:game::Crate")), json!("entity_exists:game::Crate"));
        assert_eq!(decode(json!("42")), json!("42"));
        assert_eq!(decode(json!({"a": 1})), json!({"a": 1}));
    }
}
