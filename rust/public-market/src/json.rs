use serde::Deserialize;
use serde_json::{json,Value};
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, "JSON without duplicate fields")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Unique, E> {
                Ok(Unique(json!(v)))
            }
            fn visit_unit<E: serde::de::Error>(self) -> std::result::Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut v = Vec::new();
                while let Some(Unique(x)) = a.next_element()? {
                    v.push(x);
                }
                Ok(Unique(Value::Array(v)))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut a: A,
            ) -> std::result::Result<Unique, A::Error> {
                let mut m = serde_json::Map::new();
                while let Some((k, Unique(v))) = a.next_entry::<String, Unique>()? {
                    if m.insert(k, v).is_some() {
                        return Err(serde::de::Error::custom("duplicate JSON field"));
                    }
                }
                Ok(Unique(Value::Object(m)))
            }
        }
        d.deserialize_any(Visitor)
    }
}

pub fn parse<T: serde::de::DeserializeOwned>(raw: &[u8])->crate::Result<T>{let Unique(value)=serde_json::from_slice(raw).map_err(|e|e.to_string())?;serde_json::from_value(value).map_err(|e|e.to_string())}

/// Binance bookTicker frames are normally flat. Keep the map built by the
/// duplicate-checking visitor instead of deserializing it into itself again.
pub(crate) fn binance_value(raw: &[u8]) -> crate::Result<Value> {
    let Unique(value) = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    // Preserve serde_json's special-key handling and nested-value behavior.
    if value.as_object().is_some_and(|map| map.iter().all(|(key, item)| {
        !key.starts_with('$') && !item.is_object() && !item.is_array()
    })) {
        Ok(value)
    } else {
        serde_json::from_value(value).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binance_wire_matches_original_value_and_error() {
        for raw in [
            r#"{"s":"BTCUSDT","b":"1.0000","a":"1.20","E":1800000000001,"T":null,"u":18446744073709551615}"#,
            r#"{"id":1,"result":null}"#, r#"{"error":{"code":-4,"msg":"bad"}}"#,
            r#"{"s":"a","\u0073":"b"}"#, r#"{"x":[{"s":"a","s":"b"}]}"#,
            r#"{"$serde_json::private::RawValue":"not json"}"#,
            r#"{"$serde_json::private::RawValue":"123"}"#, r#"{"x":"\u00e9","n":-0.0}"#,
            r#"{"x":true}"#, "null", "[]", "1e400", "{", r#"{} {}"#,
        ] {
            let expected = parse::<Value>(raw.as_bytes());
            let actual = binance_value(raw.as_bytes());
            assert_eq!(actual, expected, "{raw}");
            assert_eq!(serde_json::to_vec(&actual).unwrap(), serde_json::to_vec(&expected).unwrap());
        }
    }
}
