//! Bounded, strict parsing for read-only checks of provider data.

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::value::RawValue;
use std::{
    collections::BTreeSet,
    fmt,
    io::{self, Read},
};

const LIMIT: usize = 8 * 1024 * 1024;
pub(crate) type Fingerprint = [u8; 32];

pub(crate) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unrecognized, ambiguous or oversized provider data",
    )
}

/// An object with unique decoded member names, including keys in nested values.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object with unique keys")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut seen = BTreeSet::new();
                let mut fields = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                    if !seen.insert(key.clone()) {
                        return Err(de::Error::custom("duplicate key"));
                    }
                    fields.push((key, value));
                }
                Ok(Fields(fields))
            }
        }
        de.deserialize_map(Object)
    }
}

fn fields(raw: &str) -> io::Result<Fields<'_>> {
    serde_json::from_str(raw).map_err(|_| invalid())
}

fn unique_nested(raw: &RawValue, depth: usize) -> io::Result<()> {
    if depth == 64 {
        return Err(invalid());
    }
    match raw.get().as_bytes()[0] {
        b'{' => {
            for (_, value) in fields(raw.get())?.0 {
                unique_nested(value, depth + 1)?;
            }
        }
        b'[' => {
            let values: Vec<&RawValue> = serde_json::from_str(raw.get()).map_err(|_| invalid())?;
            for value in values {
                unique_nested(value, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(crate) fn config_bytes(input: &mut dyn Read) -> io::Result<String> {
    let mut text = String::new();
    input
        .take(LIMIT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| invalid())?;
    if text.len() > LIMIT {
        return Err(invalid());
    }
    Ok(text)
}

/// Strict object structure without requiring session-pointer schema.
pub(crate) fn checked_object(text: &str) -> io::Result<serde_json::Value> {
    for (_, value) in fields(text)?.0 {
        unique_nested(value, 0)?;
    }
    serde_json::from_str(text).map_err(|_| invalid())
}

#[cfg(test)]
#[test]
fn checked_settings_reject_duplicate_keys() {
    assert!(checked_object(r#"{"x":{},"\u0078":{}}"#).is_err());
    assert!(checked_object(r#"{"unknown":{"a":0,"a":1}}"#).is_err());
}
