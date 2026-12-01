//! Serde helper functions

use std::fmt;
use std::marker::PhantomData;

use ciborium::Value;
use serde::de::value::MapDeserializer;
use serde::de::{self, DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

/// Keeps the valid entries in a sequence, in order.
pub(crate) fn deserialize_vec_skip_invalid<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    deserialize_vec_skip_invalid_with_limit::<D, T, { usize::MAX }>(deserializer)
}

/// Keeps the valid entries in a sequence, in order, rejecting sequences with
/// more than `MAX` total entries (valid or invalid).
pub(crate) fn deserialize_vec_skip_invalid_with_limit<'de, D, T, const MAX: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    // Serde buffers each entry for the untagged variants, so a failed decode
    // leaves the outer sequence positioned at the next entry.
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entry<T> {
        Valid(T),
        Invalid(IgnoredAny),
    }

    impl<T> Entry<T> {
        fn into_valid(self) -> Option<T> {
            match self {
                Self::Valid(value) => Some(value),
                Self::Invalid(_) => None,
            }
        }
    }

    struct BufferedEntry<T>(Option<T>);

    impl<'de, T> Deserialize<'de> for BufferedEntry<T>
    where
        T: Deserialize<'de>,
    {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            if deserializer.is_human_readable() {
                return Entry::deserialize(deserializer).map(|entry| Self(entry.into_valid()));
            }

            // CBOR can contain integers outside Serde's untagged buffer's
            // range. Consume the whole value first so a buffering failure only
            // drops this entry instead of aborting the sequence.
            //
            // Every entry, map or positional array, goes through the same
            // untagged buffer as the human-readable path, so `T` always sees
            // the same `is_human_readable()` value.
            let value = Value::deserialize(deserializer)?;
            Ok(Self(
                value
                    .deserialized::<Entry<T>>()
                    .ok()
                    .and_then(Entry::into_valid),
            ))
        }
    }

    struct VecVisitor<T, const MAX: usize>(PhantomData<T>);

    impl<'de, T, const MAX: usize> Visitor<'de> for VecVisitor<T, MAX>
    where
        T: Deserialize<'de>,
    {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a sequence")
        }

        fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut values = Vec::new();
            let mut seen = 0usize;
            loop {
                if seen >= MAX {
                    if sequence.next_element::<IgnoredAny>()?.is_some() {
                        return Err(serde::de::Error::custom(format!(
                            "sequence exceeds maximum length of {MAX}"
                        )));
                    }
                    break;
                }
                let Some(BufferedEntry(entry)) = sequence.next_element()? else {
                    break;
                };
                seen += 1;
                if let Some(value) = entry {
                    values.push(value);
                }
            }
            Ok(values)
        }
    }

    deserializer.deserialize_seq(VecVisitor::<T, MAX>(PhantomData))
}

/// Deserializes an optional value, treating empty strings as `None`.
///
/// This is useful when external APIs return `"pubkey": ""` instead of `null`
/// or omitting the field entirely.
pub fn deserialize_empty_string_as_none<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    // First deserialize as an Option<String> to handle both null and string values
    let opt: Option<String> = Option::deserialize(deserializer)?;

    match opt {
        None => Ok(None),
        Some(s) if s.is_empty() => Ok(None),
        Some(s) => s.parse::<T>().map(Some).map_err(serde::de::Error::custom),
    }
}

/// Deserializes a flattened `extra` map, treating an empty map as `Value::Null`.
///
/// A flattened `serde_json::Value` always captures the leftover entries as an
/// object, so without this an absent `extra` would come back as `{}` and fail to
/// compare equal to the `Null` it was serialized from.
pub fn deserialize_empty_map_as_null<'de, D>(deserializer: D) -> Result<serde_json::Value, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;

    Ok(match value {
        serde_json::Value::Object(map) if map.is_empty() => serde_json::Value::Null,
        other => other,
    })
}

/// Method-neutral JSON object buffer that preserves duplicate keys so derived
/// method-specific deserializers can reject duplicate recognized fields while
/// ignoring unknown ones.
pub(crate) struct RawOptionsMap {
    entries: Vec<(String, serde_json::Value)>,
}

impl RawOptionsMap {
    /// Deserializes the buffered entries into `T`, letting `T`'s deserializer
    /// enforce field types and reject duplicate recognized keys.
    pub(crate) fn into_typed<T, E>(self) -> Result<T, E>
    where
        T: DeserializeOwned,
        E: de::Error,
    {
        T::deserialize(MapDeserializer::<_, serde_json::Error>::new(
            self.entries.into_iter(),
        ))
        .map_err(E::custom)
    }
}

impl<'de> Deserialize<'de> for RawOptionsMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RawOptionsMapVisitor;

        impl<'de> Visitor<'de> for RawOptionsMapVisitor {
            type Value = RawOptionsMap;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an options map")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: MapAccess<'de>,
            {
                let mut entries = Vec::new();

                while let Some(entry) = map.next_entry::<String, serde_json::Value>()? {
                    entries.push(entry);
                }

                Ok(RawOptionsMap { entries })
            }
        }

        deserializer.deserialize_map(RawOptionsMapVisitor)
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::PublicKey;

    #[derive(Debug, Deserialize, PartialEq)]
    struct TestStruct {
        #[serde(default, deserialize_with = "deserialize_empty_string_as_none")]
        pubkey: Option<PublicKey>,
    }

    #[test]
    fn test_empty_string_as_none() {
        let json = r#"{"pubkey": ""}"#;
        let result: TestStruct = serde_json::from_str(json).unwrap();
        assert_eq!(result.pubkey, None);
    }

    #[test]
    fn test_null_as_none() {
        let json = r#"{"pubkey": null}"#;
        let result: TestStruct = serde_json::from_str(json).unwrap();
        assert_eq!(result.pubkey, None);
    }

    #[test]
    fn test_missing_field_as_none() {
        let json = r#"{}"#;
        let result: TestStruct = serde_json::from_str(json).unwrap();
        assert_eq!(result.pubkey, None);
    }

    #[test]
    fn test_valid_pubkey() {
        let json =
            r#"{"pubkey": "02194603ffa36356f4a56b7df9371fc3192472351453ec7398b8da8117e7c3e104"}"#;
        let result: TestStruct = serde_json::from_str(json).unwrap();
        assert!(result.pubkey.is_some());
    }

    #[derive(Debug, Deserialize, PartialEq)]
    struct Flattened {
        name: String,
        #[serde(flatten, default, deserialize_with = "deserialize_empty_map_as_null")]
        extra: serde_json::Value,
    }

    #[test]
    fn test_absent_extra_fields_become_null() {
        let parsed: Flattened = serde_json::from_str(r#"{"name": "a"}"#).unwrap();
        assert_eq!(parsed.extra, serde_json::Value::Null);
    }

    #[test]
    fn test_present_extra_fields_are_kept() {
        let parsed: Flattened = serde_json::from_str(r#"{"name": "a", "ref": 42}"#).unwrap();
        assert_eq!(parsed.extra, serde_json::json!({"ref": 42}));
    }
}
