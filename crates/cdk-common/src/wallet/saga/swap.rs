//! Swap saga types

use core::fmt;

use cashu::{BlindedMessage, PreMint, PublicKey};
use serde::{Deserialize, Serialize};

use crate::{Amount, Error};

/// States specific to swap saga (wallet-side)
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapSagaState {
    /// Input proofs reserved, swap request prepared, ready to execute
    ProofsReserved,
    /// Swap request sent to mint, awaiting signatures for new proofs
    SwapRequested,
}

impl fmt::Display for SwapSagaState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProofsReserved => write!(f, "proofs_reserved"),
            Self::SwapRequested => write!(f, "swap_requested"),
        }
    }
}

impl std::str::FromStr for SwapSagaState {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "proofs_reserved" => Ok(Self::ProofsReserved),
            "swap_requested" => Ok(Self::SwapRequested),
            _ => Err(Error::InvalidOperationState),
        }
    }
}

/// Persisted unblinding material for a non-deterministic swap output.
///
/// Conditional outputs (P2PK, P2BK, HTLC) use random secrets and blinding
/// factors that cannot be re-derived from the wallet seed via NUT-13 counters.
/// Persisting them on the swap saga before submitting `POST /v1/swap` allows
/// crash recovery to unblind signatures returned by the mint.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPreMint {
    /// Pre-mint secret, blinding factor, and blinded message.
    pub pre_mint: PreMint,
    /// Ephemeral public key attached to P2BK proofs after unblinding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p2pk_e: Option<PublicKey>,
}

impl fmt::Debug for PersistedPreMint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PersistedPreMint")
            .field("amount", &self.pre_mint.amount)
            .field("keyset_id", &self.pre_mint.blinded_message.keyset_id)
            .field("pre_mint", &"[redacted]")
            .field("has_p2pk_e", &self.p2pk_e.is_some())
            .finish()
    }
}

/// Operation-specific data for Swap operations
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwapOperationData {
    /// Input amount
    pub input_amount: Amount,
    /// Output amount
    pub output_amount: Amount,
    /// Derivation counter start
    pub counter_start: Option<u32>,
    /// Derivation counter end
    pub counter_end: Option<u32>,
    /// Blinded messages for recovery
    ///
    /// Stored so that if a crash occurs after the mint accepts the swap,
    /// we can use these to query the mint for signatures and reconstruct proofs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blinded_messages: Option<Vec<BlindedMessage>>,
    /// Persisted unblinding material for non-deterministic (e.g., conditional) outputs.
    ///
    /// Stored before submitting the swap so recovery can unblind signatures
    /// that cannot be re-derived from the deterministic counter range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_mint_secrets: Option<Vec<PersistedPreMint>>,
    /// Blinded secrets (`B_`) identifying the send outputs of this swap
    /// (as opposed to change outputs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_blinded_secrets: Option<Vec<PublicKey>>,
    /// Input proof `Y` values for this swap.
    ///
    /// Stored so recovery can look up and check input proof states even when
    /// proof reservations are owned by a parent saga.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_ys: Option<Vec<PublicKey>>,
    /// Parent saga operation ID when this swap is a preparation swap for a parent operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_operation_id: Option<uuid::Uuid>,
}

impl fmt::Debug for SwapOperationData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwapOperationData")
            .field("input_amount", &self.input_amount)
            .field("output_amount", &self.output_amount)
            .field("counter_start", &self.counter_start)
            .field("counter_end", &self.counter_end)
            .field(
                "blinded_messages_count",
                &self.blinded_messages.as_ref().map(Vec::len),
            )
            .field(
                "pre_mint_secrets",
                &self.pre_mint_secrets.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "send_blinded_secrets_count",
                &self.send_blinded_secrets.as_ref().map(Vec::len),
            )
            .field("input_ys_count", &self.input_ys.as_ref().map(Vec::len))
            .field("parent_operation_id", &self.parent_operation_id)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{PersistedPreMint, SwapOperationData};
    use crate::nuts::{Id, PreMintSecrets, SecretKey};
    use crate::secret::Secret;
    use crate::Amount;

    const SECRET_MARKER: &str = "super_secret_conditional_swap_material_xyz";

    #[allow(clippy::use_debug)]
    #[test]
    fn swap_operation_data_debug_does_not_leak_secrets() {
        let keyset_id = Id::from_str("00deadbeef123456").expect("valid keyset id");
        let premints = PreMintSecrets::from_secrets(
            keyset_id,
            vec![Amount::from(8)],
            vec![Secret::new(SECRET_MARKER)],
        )
        .expect("valid premint");
        let persisted = PersistedPreMint {
            pre_mint: premints.secrets[0].clone(),
            p2pk_e: Some(SecretKey::generate().public_key()),
        };

        let persisted_debug = format!("{persisted:?}");
        assert!(
            !persisted_debug.contains(SECRET_MARKER),
            "PersistedPreMint Debug leaked secret: {persisted_debug}"
        );
        assert!(
            !persisted_debug.contains(&persisted.pre_mint.r.to_secret_hex()),
            "PersistedPreMint Debug leaked blinding factor: {persisted_debug}"
        );

        let data = SwapOperationData {
            input_amount: Amount::from(100),
            output_amount: Amount::from(100),
            counter_start: Some(0),
            counter_end: Some(4),
            blinded_messages: Some(premints.blinded_messages()),
            pre_mint_secrets: Some(vec![persisted.clone()]),
            send_blinded_secrets: Some(vec![persisted.pre_mint.blinded_message.blinded_secret]),
            input_ys: None,
            parent_operation_id: None,
        };

        let debug_output = format!("{data:?}");
        assert!(
            !debug_output.contains(SECRET_MARKER),
            "SwapOperationData Debug leaked secret: {debug_output}"
        );
        assert!(
            !debug_output.contains(&persisted.pre_mint.r.to_secret_hex()),
            "SwapOperationData Debug leaked blinding factor: {debug_output}"
        );
    }

    #[test]
    fn swap_operation_data_deserializes_legacy_json_without_optional_fields() {
        let legacy_json = r#"{
            "input_amount": 100,
            "output_amount": 99,
            "counter_start": 0,
            "counter_end": 4
        }"#;

        let data: SwapOperationData =
            serde_json::from_str(legacy_json).expect("legacy SwapOperationData JSON deserializes");
        assert_eq!(data.input_amount, Amount::from(100));
        assert_eq!(data.output_amount, Amount::from(99));
        assert_eq!(data.counter_start, Some(0));
        assert_eq!(data.counter_end, Some(4));
        assert!(data.blinded_messages.is_none());
        assert!(data.pre_mint_secrets.is_none());
        assert!(data.send_blinded_secrets.is_none());
        assert!(data.input_ys.is_none());
        assert!(data.parent_operation_id.is_none());
    }

    #[test]
    fn swap_operation_data_roundtrips_persisted_premints() {
        let keyset_id = Id::from_str("00deadbeef123456").expect("valid keyset id");
        let premints = PreMintSecrets::from_secrets(
            keyset_id,
            vec![Amount::from(8)],
            vec![Secret::new(SECRET_MARKER)],
        )
        .expect("valid premint");
        let p2pk_e = SecretKey::generate().public_key();
        let parent_id = uuid::Uuid::new_v4();
        let persisted = PersistedPreMint {
            pre_mint: premints.secrets[0].clone(),
            p2pk_e: Some(p2pk_e),
        };
        let blinded_secret = persisted.pre_mint.blinded_message.blinded_secret;

        let data = SwapOperationData {
            input_amount: Amount::from(100),
            output_amount: Amount::from(100),
            counter_start: Some(0),
            counter_end: Some(4),
            blinded_messages: Some(premints.blinded_messages()),
            pre_mint_secrets: Some(vec![persisted]),
            send_blinded_secrets: Some(vec![blinded_secret]),
            input_ys: Some(vec![SecretKey::generate().public_key()]),
            parent_operation_id: Some(parent_id),
        };

        let json = serde_json::to_string(&data).expect("serialize SwapOperationData");
        let roundtripped: SwapOperationData =
            serde_json::from_str(&json).expect("deserialize SwapOperationData");
        assert_eq!(roundtripped, data);
    }
}
