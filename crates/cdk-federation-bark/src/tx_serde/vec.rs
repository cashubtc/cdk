use bitcoin::Transaction;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub fn serialize<S>(transactions: &[Transaction], serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    transactions
        .iter()
        .map(|transaction| {
            cdk_common::util::hex::encode(bitcoin::consensus::serialize(transaction))
        })
        .collect::<Vec<_>>()
        .serialize(serializer)
}

pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<Transaction>, D::Error>
where
    D: Deserializer<'de>,
{
    Vec::<String>::deserialize(deserializer)?
        .into_iter()
        .map(|value| {
            let bytes = cdk_common::util::hex::decode(&value).map_err(serde::de::Error::custom)?;
            bitcoin::consensus::deserialize(&bytes).map_err(serde::de::Error::custom)
        })
        .collect()
}
