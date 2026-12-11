//! Canonical byte encodings that federation identifiers and signatures hash.
//!
//! Every member must produce identical bytes for the same value, so each
//! encoding has exactly one definition here.

use serde::Serialize;

use super::Result;

/// Serializes `value` as JSON with every object's keys sorted.
///
/// Field order in the Rust type and in received JSON does not change the
/// bytes, so hashes over the result are stable across members.
pub fn canonical_json_bytes<T>(value: &T) -> Result<Vec<u8>>
where
    T: Serialize + ?Sized,
{
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}

/// Appends `value` to `transcript` behind a big-endian `u32` length prefix.
///
/// The prefix makes concatenated fields unambiguous inside a hash transcript.
pub fn append_hash_bytes(transcript: &mut Vec<u8>, value: &[u8]) {
    transcript.extend_from_slice(&(value.len() as u32).to_be_bytes());
    transcript.extend_from_slice(value);
}

/// Appends UTF-8 `value` to `transcript` behind a big-endian `u32` length prefix.
pub fn append_hash_str(transcript: &mut Vec<u8>, value: &str) {
    append_hash_bytes(transcript, value.as_bytes());
}

/// Appends `value` to `transcript` behind a big-endian `u64` length prefix.
pub fn append_hash_bytes_u64(transcript: &mut Vec<u8>, value: &[u8]) {
    transcript.extend_from_slice(&(value.len() as u64).to_be_bytes());
    transcript.extend_from_slice(value);
}

/// Implements lowercase-hex `Display`, `Serialize`, and `Deserialize` for a type
/// that provides `to_hex(self) -> String` and implements `FromStr`.
macro_rules! impl_hex_display_serde {
    ($name:ident) => {
        impl core::fmt::Display for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(&self.to_hex())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let value = <String as serde::Deserialize>::deserialize(deserializer)?;
                <Self as core::str::FromStr>::from_str(&value).map_err(serde::de::Error::custom)
            }
        }
    };
}
pub(crate) use impl_hex_display_serde;

/// Implements byte access and lowercase-hex `Display`, `FromStr` and serde for
/// a `struct $name([u8; $len])` newtype.
///
/// `$kind` names the value in the
/// [`FederationError::InvalidByteLength`](super::FederationError::InvalidByteLength)
/// returned for input of the wrong length.
macro_rules! impl_fixed_bytes {
    ($name:ident, $len:literal, $kind:literal) => {
        impl $name {
            /// Construct from raw bytes.
            #[must_use]
            pub const fn from_bytes(bytes: [u8; $len]) -> Self {
                Self(bytes)
            }

            /// Parse from a byte slice of exactly the right length.
            pub fn from_slice(bytes: &[u8]) -> $crate::federation::Result<Self> {
                let bytes: [u8; $len] = bytes.try_into().map_err(|_| {
                    $crate::federation::FederationError::InvalidByteLength {
                        kind: $kind,
                        expected: $len,
                        found: bytes.len(),
                    }
                })?;
                Ok(Self(bytes))
            }

            /// Parse from hexadecimal.
            pub fn from_hex<S>(hex: S) -> $crate::federation::Result<Self>
            where
                S: AsRef<str>,
            {
                let bytes = $crate::util::hex::decode(hex.as_ref())?;
                Self::from_slice(&bytes)
            }

            /// Return the raw bytes.
            #[must_use]
            pub const fn to_bytes(self) -> [u8; $len] {
                self.0
            }

            /// Return lowercase hexadecimal.
            #[must_use]
            pub fn to_hex(self) -> String {
                $crate::util::hex::encode(self.0)
            }
        }

        impl core::str::FromStr for $name {
            type Err = $crate::federation::FederationError;

            fn from_str(value: &str) -> $crate::federation::Result<Self> {
                Self::from_hex(value)
            }
        }

        $crate::federation::canonical::impl_hex_display_serde!($name);
    };
}
pub(crate) use impl_fixed_bytes;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::ser::SerializeMap;
    use serde::{Serialize, Serializer};
    use serde_json::json;

    use super::*;

    #[test]
    fn canonical_json_sorts_nested_object_keys() {
        let first = json!({"b": 1, "a": {"d": [{"z": 1, "y": 2}], "c": null}});
        let second = json!({"a": {"c": null, "d": [{"y": 2, "z": 1}]}, "b": 1});

        let bytes = canonical_json_bytes(&first).expect("encode first");
        assert_eq!(bytes, canonical_json_bytes(&second).expect("encode second"));
        assert_eq!(
            bytes,
            br#"{"a":{"c":null,"d":[{"y":2,"z":1}]},"b":1}"#.to_vec()
        );
    }

    #[test]
    fn canonical_json_handles_rust_types_and_edge_cases() {
        #[derive(Serialize)]
        enum SampleEnum {
            Unit,
            Newtype(u64),
            Tuple(u8, &'static str),
            Struct { z_field: bool, a_field: i64 },
        }

        #[derive(Serialize)]
        struct SampleStruct {
            z_str: &'static str,
            m_map: BTreeMap<u16, SampleEnum>,
            a_opt: Option<u32>,
            b_none: Option<u32>,
            c_float: f64,
            d_nan: f64,
            e_tuple: (i32, Vec<u8>),
        }

        let mut map = BTreeMap::new();
        map.insert(10, SampleEnum::Unit);
        map.insert(2, SampleEnum::Newtype(42));
        map.insert(3, SampleEnum::Tuple(7, "quote\"and\\slash\n\u{0001}"));
        map.insert(
            1,
            SampleEnum::Struct {
                z_field: true,
                a_field: -99,
            },
        );

        let sample = SampleStruct {
            z_str: "hello\tworld\"\\",
            m_map: map,
            a_opt: Some(123),
            b_none: None,
            c_float: 1.5,
            d_nan: f64::NAN,
            e_tuple: (-5, vec![0, 1, 255]),
        };

        let bytes = canonical_json_bytes(&sample).expect("canonical sample");
        assert!(bytes.starts_with(br#"{"a_opt":123,"b_none":null,"c_float":1.5,"d_nan":null,"#));
    }

    #[test]
    fn canonical_json_deduplicates_map_keys_keeping_last_value() {
        struct DuplicateKeyMap;

        impl Serialize for DuplicateKeyMap {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("b", &1)?;
                map.serialize_entry("a", &2)?;
                map.serialize_entry("b", &3)?;
                map.end()
            }
        }

        let bytes = canonical_json_bytes(&DuplicateKeyMap).expect("canonical duplicate map");
        assert_eq!(bytes, br#"{"a":2,"b":3}"#.to_vec());
    }

    #[test]
    fn canonical_json_encodes_bool_map_keys() {
        let mut map = BTreeMap::new();
        map.insert(true, 1_u8);
        map.insert(false, 0_u8);
        let bytes = canonical_json_bytes(&map).expect("canonical bool map");
        assert_eq!(bytes, br#"{"false":0,"true":1}"#.to_vec());
    }

    #[test]
    fn hash_bytes_are_length_prefixed() {
        let mut transcript = Vec::new();
        append_hash_bytes(&mut transcript, b"ab");
        append_hash_bytes(&mut transcript, b"");

        assert_eq!(transcript, vec![0, 0, 0, 2, b'a', b'b', 0, 0, 0, 0]);
    }
}
