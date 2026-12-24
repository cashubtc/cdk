use std::sync::Arc;

use ldk_node::payment::PaymentDirection;
use serde::Deserialize;

use crate::CdkLdkNode;

#[derive(Clone)]
pub struct AppState {
    pub node: Arc<CdkLdkNode>,
}

// Custom deserializer for optional u32 that handles empty strings
pub fn deserialize_optional_u32<'de, D>(deserializer: D) -> Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => s.parse::<u32>().map(Some).map_err(serde::de::Error::custom),
    }
}

// Custom deserializer for optional u64 that handles empty strings
pub fn deserialize_optional_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => s.parse::<u64>().map(Some).map_err(serde::de::Error::custom),
    }
}

// Custom deserializer for optional f64 that handles empty strings
pub fn deserialize_optional_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => s.parse::<f64>().map(Some).map_err(serde::de::Error::custom),
    }
}

/// Get paginated payments with efficient filtering and sorting
pub fn get_paginated_payments_streaming(
    node: &ldk_node::Node,
    filter: &str,
    skip: usize,
    take: usize,
) -> Result<(Vec<ldk_node::payment::PaymentDetails>, usize), crate::Error> {
    let mut payments = crate::filtered_payments(node, |p| match filter {
        "incoming" => p.direction == PaymentDirection::Inbound,
        "outgoing" => p.direction == PaymentDirection::Outbound,
        _ => true,
    })?;
    payments.sort_unstable_by_key(|p| std::cmp::Reverse(p.latest_update_timestamp));
    let total = payments.len();
    Ok((payments.into_iter().skip(skip).take(take).collect(), total))
}
