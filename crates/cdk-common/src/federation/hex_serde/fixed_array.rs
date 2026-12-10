use serde::{de, Deserialize, Deserializer, Serializer};

/// Serialize a fixed-length byte array as lowercase hexadecimal.
pub fn serialize<const N: usize, S>(bytes: &[u8; N], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&crate::util::hex::encode(bytes))
}

/// Deserialize a fixed-length byte array from hexadecimal.
pub fn deserialize<'de, const N: usize, D>(deserializer: D) -> Result<[u8; N], D::Error>
where
    D: Deserializer<'de>,
{
    let encoded = String::deserialize(deserializer)?;
    let bytes = crate::util::hex::decode(&encoded).map_err(de::Error::custom)?;
    bytes.try_into().map_err(|bytes: Vec<u8>| {
        de::Error::custom(format!("expected {N} bytes, found {}", bytes.len()))
    })
}
