//! Send saga types

use core::fmt;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::nuts::Proofs;
use crate::{Amount, Error};

/// States specific to send saga
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendSagaState {
    /// Proofs selected and reserved for sending, ready to create token
    ProofsReserved,
    /// Token created and ready to share, proofs marked as pending spent awaiting claim
    TokenCreated,
    /// Rollback in progress, reclaiming proofs via swap (transient state)
    RollingBack,
}

impl fmt::Display for SendSagaState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProofsReserved => write!(f, "proofs_reserved"),
            Self::TokenCreated => write!(f, "token_created"),
            Self::RollingBack => write!(f, "rolling_back"),
        }
    }
}

impl std::str::FromStr for SendSagaState {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proofs_reserved" => Ok(Self::ProofsReserved),
            "token_created" => Ok(Self::TokenCreated),
            "rolling_back" => Ok(Self::RollingBack),
            _ => Err(Error::InvalidOperationState),
        }
    }
}

/// Persisted context for a send operation's preparation swap.
///
/// Recorded on the parent send saga before the child swap is submitted so
/// crash recovery can coordinate with the child swap and reconstruct the
/// outgoing token and pending transaction if the mint committed the swap.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendSwapPreparation {
    /// Operation ID of the child swap saga performing the preparation swap.
    pub swap_operation_id: uuid::Uuid,
    /// Total fee (swap fee + send fee) to record on the outgoing transaction.
    pub fee: Amount,
    /// Memo to embed in the outgoing token and transaction when `include_memo` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_memo: Option<String>,
    /// Metadata to record on the outgoing transaction.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub metadata: HashMap<String, String>,
    /// Direct proofs included in the token alongside the swapped send proofs (if any).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_proofs: Proofs,
}

impl fmt::Debug for SendSwapPreparation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendSwapPreparation")
            .field("swap_operation_id", &self.swap_operation_id)
            .field("fee", &self.fee)
            .field("token_memo", &self.token_memo)
            .field("metadata", &self.metadata)
            .field("direct_proofs_count", &self.direct_proofs.len())
            .finish()
    }
}

/// Operation-specific data for Send operations
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOperationData {
    /// Target amount to send
    pub amount: Amount,
    /// Memo for the send
    pub memo: Option<String>,
    /// Derivation counter start
    pub counter_start: Option<u32>,
    /// Derivation counter end
    pub counter_end: Option<u32>,
    /// Token data (when in Pending/Finalized state)
    pub token: Option<String>,
    /// Proofs being sent
    pub proofs: Option<Proofs>,
    /// Linked preparation swap metadata while confirming a send that requires a swap
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_preparation: Option<SendSwapPreparation>,
}

impl fmt::Debug for SendOperationData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SendOperationData")
            .field("amount", &self.amount)
            .field("memo", &self.memo)
            .field("counter_start", &self.counter_start)
            .field("counter_end", &self.counter_end)
            .field("token", &self.token.as_ref().map(|_| "[redacted]"))
            .field("proofs", &self.proofs.as_ref().map(|_| "[redacted]"))
            .field("swap_preparation", &self.swap_preparation)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::str::FromStr;

    use super::{SendOperationData, SendSwapPreparation};
    use crate::nuts::{Id, Proof, SecretKey};
    use crate::secret::Secret;
    use crate::Amount;

    const SECRET_MARKER: &str = "super_secret_spending_material_xyz";
    const TOKEN_MARKER: &str = "cashuB_super_secret_bearer_token_marker";

    #[allow(clippy::use_debug)]
    #[test]
    fn send_operation_data_debug_does_not_leak_spending_secrets() {
        let keyset_id = Id::from_str("00deadbeef123456").expect("valid keyset id");
        let proof = Proof::new(
            Amount::from(1),
            keyset_id,
            Secret::new(SECRET_MARKER),
            SecretKey::generate().public_key(),
        );

        let data = SendOperationData {
            amount: Amount::from(1),
            memo: None,
            counter_start: None,
            counter_end: None,
            token: Some(TOKEN_MARKER.to_string()),
            proofs: Some(vec![proof.clone()]),
            swap_preparation: Some(SendSwapPreparation {
                swap_operation_id: uuid::Uuid::new_v4(),
                fee: Amount::ZERO,
                token_memo: None,
                metadata: HashMap::new(),
                direct_proofs: vec![proof],
            }),
        };

        let debug_output = format!("{data:?}");
        assert!(
            !debug_output.contains(SECRET_MARKER),
            "SendOperationData Debug leaked a proof spending secret: {debug_output}"
        );
        assert!(
            !debug_output.contains(TOKEN_MARKER),
            "SendOperationData Debug leaked the bearer token: {debug_output}"
        );
    }

    #[test]
    fn send_operation_data_deserializes_legacy_json_without_swap_preparation() {
        let legacy_json = r#"{
            "amount": 10,
            "memo": "hello",
            "counter_start": null,
            "counter_end": null,
            "token": null,
            "proofs": null
        }"#;

        let data: SendOperationData =
            serde_json::from_str(legacy_json).expect("legacy SendOperationData JSON deserializes");
        assert_eq!(data.amount, Amount::from(10));
        assert_eq!(data.memo.as_deref(), Some("hello"));
        assert!(data.token.is_none());
        assert!(data.proofs.is_none());
        assert!(data.swap_preparation.is_none());
    }
}
