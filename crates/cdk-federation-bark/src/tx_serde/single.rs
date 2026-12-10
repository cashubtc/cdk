use bitcoin::Transaction;
use serde::{Deserialize, Deserializer, Serializer};

pub fn serialize<S>(transaction: &Transaction, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(&cdk_common::util::hex::encode(
        bitcoin::consensus::serialize(transaction),
    ))
}

pub fn deserialize<'de, D>(deserializer: D) -> Result<Transaction, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    let bytes = cdk_common::util::hex::decode(&value).map_err(serde::de::Error::custom)?;
    bitcoin::consensus::deserialize(&bytes).map_err(serde::de::Error::custom)
}
