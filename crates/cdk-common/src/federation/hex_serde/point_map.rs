use std::collections::BTreeMap;

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};

use crate::federation::MemberId;

/// Serialize a map of member compressed secp256k1 points as lowercase hexadecimal.
pub fn serialize<S>(points: &BTreeMap<MemberId, [u8; 33]>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    points
        .iter()
        .map(|(member, point)| (*member, crate::util::hex::encode(point)))
        .collect::<BTreeMap<_, _>>()
        .serialize(serializer)
}

/// Deserialize a map of member compressed secp256k1 points from hexadecimal.
pub fn deserialize<'de, D>(deserializer: D) -> Result<BTreeMap<MemberId, [u8; 33]>, D::Error>
where
    D: Deserializer<'de>,
{
    BTreeMap::<MemberId, String>::deserialize(deserializer)?
        .into_iter()
        .map(|(member, encoded)| {
            let bytes = crate::util::hex::decode(&encoded).map_err(de::Error::custom)?;
            let point = bytes.try_into().map_err(|bytes: Vec<u8>| {
                de::Error::custom(format!(
                    "compressed secp256k1 point must be 33 bytes, found {}",
                    bytes.len()
                ))
            })?;
            Ok((member, point))
        })
        .collect()
}
