use serde::{de, Deserialize, Deserializer, Serializer};

/// Serialize a byte slice as lowercase hexadecimal.
pub fn serialize<S>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&crate::util::hex::encode(bytes))
}

/// Deserialize a byte vector from hexadecimal.
pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    let encoded = String::deserialize(deserializer)?;
    crate::util::hex::decode(&encoded).map_err(de::Error::custom)
}
