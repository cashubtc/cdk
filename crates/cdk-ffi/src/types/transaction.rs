//! Transaction-related FFI types

use core::fmt;
use std::collections::HashMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::amount::{Amount, CurrencyUnit};
use super::keys::PublicKey;
use super::mint::MintUrl;
use super::proof::Proofs;
use super::quote::PaymentMethod;
use crate::error::FfiError;

/// FFI-compatible Transaction
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct Transaction {
    /// Transaction ID
    pub id: TransactionId,
    /// Mint URL
    pub mint_url: MintUrl,
    /// Transaction direction
    pub direction: TransactionDirection,
    /// Amount
    pub amount: Amount,
    /// Fee
    pub fee: Amount,
    /// Currency Unit
    pub unit: CurrencyUnit,
    /// Proof Ys (Y values from proofs)
    pub ys: Vec<PublicKey>,
    /// Unix timestamp
    pub timestamp: u64,
    /// Memo
    pub memo: Option<String>,
    /// User-defined metadata
    pub metadata: HashMap<String, String>,
    /// Quote ID if this is a mint or melt transaction
    pub quote_id: Option<String>,
    /// Payment request (e.g., BOLT11 invoice, BOLT12 offer)
    pub payment_request: Option<String>,
    /// Payment proof (e.g., preimage for Lightning melt transactions)
    pub payment_proof: Option<String>,
    /// Payment method (e.g., Bolt11, Bolt12) for mint/melt transactions
    pub payment_method: Option<PaymentMethod>,
    /// Saga ID if this transaction was part of a saga
    pub saga_id: Option<String>,
    /// Transaction status
    #[serde(default)]
    pub status: TransactionStatus,
}

impl fmt::Debug for Transaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction")
            .field("id", &self.id)
            .field("mint_url", &self.mint_url)
            .field("direction", &self.direction)
            .field("amount", &self.amount)
            .field("fee", &self.fee)
            .field("unit", &self.unit)
            .field("ys", &self.ys)
            .field("timestamp", &self.timestamp)
            .field("memo", &self.memo)
            .field("metadata", &self.metadata)
            .field("quote_id", &self.quote_id)
            .field("payment_request", &self.payment_request)
            .field(
                "payment_proof",
                &self.payment_proof.as_ref().map(|_| "[REDACTED]"),
            )
            .field("payment_method", &self.payment_method)
            .field("saga_id", &self.saga_id)
            .field("status", &self.status)
            .finish()
    }
}

impl From<cdk::wallet::types::Transaction> for Transaction {
    fn from(tx: cdk::wallet::types::Transaction) -> Self {
        Self {
            id: tx.id().into(),
            mint_url: tx.mint_url.into(),
            direction: tx.direction.into(),
            amount: tx.amount.into(),
            fee: tx.fee.into(),
            unit: tx.unit.into(),
            ys: tx.ys.into_iter().map(Into::into).collect(),
            timestamp: tx.timestamp,
            memo: tx.memo,
            metadata: tx.metadata,
            quote_id: tx.quote_id,
            payment_request: tx.payment_request,
            payment_proof: tx.payment_proof,
            payment_method: tx.payment_method.map(Into::into),
            saga_id: tx.saga_id.map(|id| id.to_string()),
            status: tx.status.into(),
        }
    }
}

/// Convert FFI Transaction to CDK Transaction
impl TryFrom<Transaction> for cdk::wallet::types::Transaction {
    type Error = FfiError;

    fn try_from(tx: Transaction) -> Result<Self, Self::Error> {
        let cdk_ys: Result<Vec<cdk::nuts::ProofId>, _> =
            tx.ys.into_iter().map(|pk| pk.try_into()).collect();
        let cdk_ys = cdk_ys?;

        Ok(Self {
            mint_url: tx.mint_url.try_into()?,
            direction: tx.direction.into(),
            amount: tx.amount.into(),
            fee: tx.fee.into(),
            unit: tx.unit.into(),
            ys: cdk_ys,
            timestamp: tx.timestamp,
            memo: tx.memo,
            metadata: tx.metadata,
            quote_id: tx.quote_id,
            payment_request: tx.payment_request,
            payment_proof: tx.payment_proof,
            payment_method: tx.payment_method.map(Into::into),
            saga_id: tx
                .saga_id
                .map(|id| Uuid::from_str(&id))
                .transpose()
                .map_err(|e| FfiError::internal(format!("Invalid saga_id: {}", e)))?,
            status: tx.status.into(),
        })
    }
}

impl Transaction {
    /// Convert Transaction to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode Transaction from JSON string
#[uniffi::export]
pub fn decode_transaction(json: String) -> Result<Transaction, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode Transaction to JSON string
#[uniffi::export]
pub fn encode_transaction(transaction: Transaction) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&transaction)?)
}

/// Check if a transaction matches the given filter conditions
#[uniffi::export]
pub fn transaction_matches_conditions(
    transaction: &Transaction,
    mint_url: Option<MintUrl>,
    direction: Option<TransactionDirection>,
    unit: Option<CurrencyUnit>,
) -> Result<bool, FfiError> {
    let cdk_transaction: cdk::wallet::types::Transaction = transaction.clone().try_into()?;
    let cdk_mint_url = mint_url.map(|url| url.try_into()).transpose()?;
    let cdk_direction = direction.map(Into::into);
    let cdk_unit = unit.map(Into::into);
    Ok(cdk_transaction.matches_conditions(&cdk_mint_url, &cdk_direction, &cdk_unit))
}

/// FFI-compatible TransactionDirection
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum TransactionDirection {
    /// Incoming transaction (i.e., receive or mint)
    Incoming,
    /// Outgoing transaction (i.e., send or melt)
    Outgoing,
}

impl From<cdk::wallet::types::TransactionDirection> for TransactionDirection {
    fn from(direction: cdk::wallet::types::TransactionDirection) -> Self {
        match direction {
            cdk::wallet::types::TransactionDirection::Incoming => TransactionDirection::Incoming,
            cdk::wallet::types::TransactionDirection::Outgoing => TransactionDirection::Outgoing,
        }
    }
}

impl From<TransactionDirection> for cdk::wallet::types::TransactionDirection {
    fn from(direction: TransactionDirection) -> Self {
        match direction {
            TransactionDirection::Incoming => cdk::wallet::types::TransactionDirection::Incoming,
            TransactionDirection::Outgoing => cdk::wallet::types::TransactionDirection::Outgoing,
        }
    }
}

/// FFI-compatible transaction status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, uniffi::Enum)]
pub enum TransactionStatus {
    /// The transaction is still in progress.
    Pending,
    /// The transaction completed successfully.
    #[default]
    Completed,
    /// The transaction failed or was revoked.
    Failed,
}

impl From<cdk::wallet::types::TransactionStatus> for TransactionStatus {
    fn from(status: cdk::wallet::types::TransactionStatus) -> Self {
        match status {
            cdk::wallet::types::TransactionStatus::Pending => Self::Pending,
            cdk::wallet::types::TransactionStatus::Completed => Self::Completed,
            cdk::wallet::types::TransactionStatus::Failed => Self::Failed,
        }
    }
}

impl From<TransactionStatus> for cdk::wallet::types::TransactionStatus {
    fn from(status: TransactionStatus) -> Self {
        match status {
            TransactionStatus::Pending => Self::Pending,
            TransactionStatus::Completed => Self::Completed,
            TransactionStatus::Failed => Self::Failed,
        }
    }
}

/// FFI-compatible TransactionId
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
#[serde(transparent)]
pub struct TransactionId {
    /// Hex-encoded transaction ID (64 characters)
    pub hex: String,
}

impl TransactionId {
    /// Create a new TransactionId from hex string
    pub fn from_hex(hex: String) -> Result<Self, FfiError> {
        // Validate hex string length (should be 64 characters for 32 bytes)
        if hex.len() != 64 {
            return Err(FfiError::internal(
                "Transaction ID hex must be exactly 64 characters (32 bytes)",
            ));
        }

        // Validate hex format
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(FfiError::internal(
                "Transaction ID hex contains invalid characters",
            ));
        }

        Ok(Self { hex })
    }

    /// Create a legacy proof-derived transaction ID.
    pub fn from_proofs(proofs: &Proofs) -> Result<Self, FfiError> {
        let cdk_proofs: Result<Vec<cdk::nuts::Proof>, _> =
            proofs.iter().map(|p| p.clone().try_into()).collect();
        let cdk_proofs = cdk_proofs?;
        let id = cdk::wallet::types::TransactionId::from_proofs(cdk_proofs)?;
        Ok(Self {
            hex: id.to_string(),
        })
    }

    /// Create a transaction ID from a wallet saga ID.
    pub fn from_saga_id(saga_id: String) -> Result<Self, FfiError> {
        let saga_id = Uuid::parse_str(&saga_id)
            .map_err(|error| FfiError::internal(format!("Invalid saga ID: {error}")))?;
        Ok(Self {
            hex: cdk::wallet::types::TransactionId::from_saga_id(saga_id).to_string(),
        })
    }
}

impl From<cdk::wallet::types::TransactionId> for TransactionId {
    fn from(id: cdk::wallet::types::TransactionId) -> Self {
        Self {
            hex: id.to_string(),
        }
    }
}

impl TryFrom<TransactionId> for cdk::wallet::types::TransactionId {
    type Error = FfiError;

    fn try_from(id: TransactionId) -> Result<Self, Self::Error> {
        cdk::wallet::types::TransactionId::from_hex(&id.hex)
            .map_err(|e| FfiError::internal(format!("Invalid transaction ID: {}", e)))
    }
}

/// FFI-compatible AuthProof
#[derive(Clone, Serialize, Deserialize, uniffi::Record)]
pub struct AuthProof {
    /// Keyset ID
    pub keyset_id: String,
    /// Secret message
    pub secret: String,
    /// Unblinded signature (C)
    pub c: String,
    /// Y value (hash_to_curve of secret)
    pub y: String,
    /// Optional request-binding witness (v3 blind auth, NUT-22)
    #[uniffi(default = None)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<String>,
}

impl fmt::Debug for AuthProof {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthProof")
            .field("keyset_id", &self.keyset_id)
            .field("secret", &"[REDACTED]")
            .field("c", &self.c)
            .field("y", &self.y)
            .field("witness", &self.witness.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl From<cdk::nuts::AuthProof> for AuthProof {
    fn from(auth_proof: cdk::nuts::AuthProof) -> Self {
        Self {
            keyset_id: auth_proof.keyset_id.to_string(),
            secret: auth_proof.secret.to_string(),
            c: auth_proof.c.to_string(),
            y: auth_proof
                .y()
                .map(|y| y.to_string())
                .unwrap_or_else(|_| "".to_string()),
            witness: auth_proof.witness.map(|w| w.as_str().to_owned()),
        }
    }
}

impl TryFrom<AuthProof> for cdk::nuts::AuthProof {
    type Error = FfiError;

    fn try_from(auth_proof: AuthProof) -> Result<Self, Self::Error> {
        use std::str::FromStr;
        let keyset_id = cdk::nuts::Id::from_str(&auth_proof.keyset_id)
            .map_err(|e| FfiError::internal(format!("Invalid keyset ID: {}", e)))?;
        let witness = auth_proof
            .witness
            .map(cdk::nuts::nut10::nutroot::RawNutrootWitness::new)
            .transpose()
            .map_err(|e| FfiError::internal(format!("Invalid auth proof witness: {}", e)))?;
        Ok(Self {
            keyset_id,
            secret: {
                use std::str::FromStr;
                cdk::secret::Secret::from_str(&auth_proof.secret)
                    .map_err(|e| FfiError::internal(format!("Invalid secret: {}", e)))?
            },
            c: cdk::nuts::DhkePoint::from_hex_for_version(&auth_proof.c, keyset_id.get_version())
                .map_err(|e| FfiError::internal(format!("Invalid DHKE point: {}", e)))?,
            dleq: None, // FFI doesn't expose DLEQ proofs for simplicity
            witness,
        })
    }
}

impl AuthProof {
    /// Convert AuthProof to JSON string
    pub fn to_json(&self) -> Result<String, FfiError> {
        Ok(serde_json::to_string(self)?)
    }
}

/// Decode AuthProof from JSON string
#[uniffi::export]
pub fn decode_auth_proof(json: String) -> Result<AuthProof, FfiError> {
    Ok(serde_json::from_str(&json)?)
}

/// Encode AuthProof to JSON string
#[uniffi::export]
pub fn encode_auth_proof(proof: AuthProof) -> Result<String, FfiError> {
    Ok(serde_json::to_string(&proof)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transaction_and_auth_proof_debug_redact_secrets() {
        let payment_proof = "ffi-transaction-payment-preimage";
        let auth_secret = "ffi-auth-proof-secret";
        let transaction = Transaction {
            id: TransactionId {
                hex: "00".repeat(32),
            },
            mint_url: MintUrl {
                url: "https://mint.example.com".to_string(),
            },
            direction: TransactionDirection::Outgoing,
            amount: Amount::new(10),
            fee: Amount::new(1),
            unit: CurrencyUnit::Sat,
            ys: vec![],
            timestamp: 42,
            memo: None,
            metadata: HashMap::new(),
            quote_id: Some("public-quote-id".to_string()),
            payment_request: None,
            payment_proof: Some(payment_proof.to_string()),
            payment_method: None,
            saga_id: None,
            status: TransactionStatus::Completed,
        };
        let auth_proof = AuthProof {
            keyset_id: "public-keyset-id".to_string(),
            secret: auth_secret.to_string(),
            c: "public-signature".to_string(),
            y: "public-y".to_string(),
            witness: Some("secret-witness-sig".to_string()),
        };

        let transaction_debug = format!("{transaction:?}");
        let auth_debug = format!("{auth_proof:?}");

        assert!(transaction_debug.contains("public-quote-id"));
        assert!(auth_debug.contains("public-keyset-id"));
        assert!(!transaction_debug.contains(payment_proof));
        assert!(!auth_debug.contains(auth_secret));
        assert!(!auth_debug.contains("secret-witness-sig"));
    }

    #[test]
    fn v3_auth_proof_round_trips_witness_and_verifies_request() {
        use std::str::FromStr;

        use cdk::nuts::nut01::BlsG1PublicKey;
        use cdk::nuts::nut22::AuthorizedRequest;
        use cdk::nuts::Id;
        use cdk::secret::Secret;

        let (secret, spend_key) = Secret::generate_v3();
        let mut rust_proof = cdk::nuts::AuthProof {
            keyset_id: Id::from_str(
                "020000000000000000000000000000000000000000000000000000000000000001",
            )
            .expect("v3 keyset id"),
            secret,
            c: BlsG1PublicKey::hash_to_curve(b"auth-c").into(),
            dleq: None,
            witness: None,
        };
        let request = AuthorizedRequest::new("POST", "/v1/swap", br#"{"inputs":[],"outputs":[]}"#);
        rust_proof
            .sign_request(&request, &spend_key)
            .expect("sign v3 auth proof");
        assert!(rust_proof.witness.is_some());

        let ffi_proof: AuthProof = rust_proof.clone().into();
        assert_eq!(
            ffi_proof.witness.as_deref(),
            rust_proof.witness.as_ref().map(|w| w.as_str())
        );

        let round_tripped: cdk::nuts::AuthProof =
            ffi_proof.try_into().expect("convert FFI AuthProof back");
        assert_eq!(round_tripped.witness, rust_proof.witness);
        round_tripped
            .verify_request(&request)
            .expect("round-tripped v3 AuthProof must still verify request");
    }
}
