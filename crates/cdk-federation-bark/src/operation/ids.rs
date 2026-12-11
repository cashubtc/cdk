//! Canonical Bark identifiers, digests, and VTXO custody locators.

use core::fmt;

use bitcoin::hashes::sha256::Hash as Sha256Hash;
use bitcoin::hashes::Hash;
use cdk_common::federation::canonical::append_hash_bytes;
use cdk_common::federation::{FederationError, FederationId, FederationOperationId, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    ensure_quote, invalid_bark, FederationBarkSemanticPhase, BARK_ACTION_ID_DOMAIN,
    BARK_EXIT_EXTERNAL_ID_DOMAIN, BARK_RECEIVE_ALLOCATION_DOMAIN, BARK_REFRESH_EXTERNAL_ID_DOMAIN,
    BARK_REVOCATION_EXTERNAL_ID_DOMAIN, BARK_SEND_EXTERNAL_ID_DOMAIN,
};

macro_rules! bark_hash_type {
    ($name:ident, $len:literal, $description:literal) => {
        #[doc = $description]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name([u8; $len]);

        impl $name {
            /// Construct a canonical non-zero identifier.
            pub fn from_bytes(bytes: [u8; $len]) -> Result<Self> {
                if bytes == [0; $len] {
                    return Err(invalid_bark(concat!(
                        stringify!($name),
                        " must be non-zero"
                    )));
                }
                Ok(Self(bytes))
            }

            /// Parse a lowercase or uppercase hexadecimal identifier.
            pub fn from_hex(value: &str) -> Result<Self> {
                let bytes = cdk_common::util::hex::decode(value)?;
                let bytes: [u8; $len] = bytes.try_into().map_err(|bytes: Vec<u8>| {
                    FederationError::InvalidByteLength {
                        kind: stringify!($name),
                        expected: $len,
                        found: bytes.len(),
                    }
                })?;
                Self::from_bytes(bytes)
            }

            /// Return the canonical bytes.
            #[must_use]
            pub const fn to_bytes(self) -> [u8; $len] {
                self.0
            }

            /// Return lowercase hexadecimal form.
            #[must_use]
            pub fn to_hex(self) -> String {
                cdk_common::util::hex::encode(self.0)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.to_hex())
            }
        }

        impl Serialize for $name {
            fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
            where
                S: Serializer,
            {
                serializer.serialize_str(&self.to_hex())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                let value = String::deserialize(deserializer)?;
                Self::from_hex(&value).map_err(serde::de::Error::custom)
            }
        }
    };
}

bark_hash_type!(
    FederationBarkActionId,
    32,
    "Stable identifier for one federated Bark economic action."
);
bark_hash_type!(
    FederationBarkDigest,
    32,
    "Domain-specific commitment to canonical Bark data."
);
bark_hash_type!(
    FederationBarkVtxoId,
    36,
    "Canonical 36-byte Bark virtual transaction output identifier."
);
bark_hash_type!(
    FederationBarkExternalId,
    32,
    "Federation-internal identity for one accepted external side-effect request."
);

impl FederationBarkActionId {
    /// Derive the frozen v1 action ID for one object in an accepted operation.
    pub fn derive(
        federation_id: FederationId,
        accepted_operation_id: FederationOperationId,
        phase: FederationBarkSemanticPhase,
        object_ordinal: u32,
    ) -> Result<Self> {
        let mut transcript = Vec::new();
        transcript.extend_from_slice(BARK_ACTION_ID_DOMAIN);
        transcript.extend_from_slice(&federation_id.to_bytes());
        transcript.extend_from_slice(&accepted_operation_id.to_bytes());
        transcript.extend_from_slice(&phase.code().to_be_bytes());
        transcript.extend_from_slice(&object_ordinal.to_be_bytes());
        Self::from_bytes(Sha256Hash::hash(&transcript).to_byte_array())
    }

    /// Derive the initial receive action from its preallocated Cashu quote.
    ///
    /// Receive intent is the first accepted operation, so it has no prior
    /// journal operation to reference. The frozen action derivation is fed a
    /// domain-separated synthetic allocation reference bound to federation
    /// and quote, avoiding a circular operation-ID dependency.
    pub fn derive_receive_intent(federation_id: FederationId, quote: &str) -> Result<Self> {
        ensure_quote(quote)?;
        let mut allocation = Vec::new();
        append_hash_bytes(&mut allocation, BARK_RECEIVE_ALLOCATION_DOMAIN);
        append_hash_bytes(&mut allocation, &federation_id.to_bytes());
        append_hash_bytes(&mut allocation, quote.as_bytes());
        let allocation =
            FederationOperationId::from_bytes(Sha256Hash::hash(&allocation).to_byte_array());
        Self::derive(
            federation_id,
            allocation,
            FederationBarkSemanticPhase::ReceiveIntent,
            0,
        )
    }
}

impl FederationBarkExternalId {
    fn derive_with_domain(
        domain: &[u8],
        zero_attempt_err: &'static str,
        action_id: FederationBarkActionId,
        predecessor_operation_id: FederationOperationId,
        attempt: u32,
    ) -> Result<Self> {
        if attempt == 0 {
            return Err(invalid_bark(zero_attempt_err));
        }
        let mut transcript = Vec::new();
        append_hash_bytes(&mut transcript, domain);
        append_hash_bytes(&mut transcript, &action_id.to_bytes());
        append_hash_bytes(&mut transcript, &predecessor_operation_id.to_bytes());
        append_hash_bytes(&mut transcript, &attempt.to_be_bytes());
        Self::from_bytes(Sha256Hash::hash(&transcript).to_byte_array())
    }

    /// Derive the frozen execution identity for one outgoing Lightning action.
    pub fn derive_lightning_send(
        action_id: FederationBarkActionId,
        predecessor_operation_id: FederationOperationId,
        attempt: u32,
    ) -> Result<Self> {
        Self::derive_with_domain(
            BARK_SEND_EXTERNAL_ID_DOMAIN,
            "Bark send attempt must be non-zero",
            action_id,
            predecessor_operation_id,
            attempt,
        )
    }

    /// Derive the frozen execution identity for one failed-send revocation.
    pub fn derive_failed_send_revocation(
        action_id: FederationBarkActionId,
        predecessor_operation_id: FederationOperationId,
        attempt: u32,
    ) -> Result<Self> {
        Self::derive_with_domain(
            BARK_REVOCATION_EXTERNAL_ID_DOMAIN,
            "Bark revocation attempt must be non-zero",
            action_id,
            predecessor_operation_id,
            attempt,
        )
    }

    /// Derive the frozen execution identity for one refresh round.
    pub fn derive_refresh(
        action_id: FederationBarkActionId,
        predecessor_operation_id: FederationOperationId,
        attempt: u32,
    ) -> Result<Self> {
        Self::derive_with_domain(
            BARK_REFRESH_EXTERNAL_ID_DOMAIN,
            "Bark refresh attempt must be non-zero",
            action_id,
            predecessor_operation_id,
            attempt,
        )
    }

    /// Derive the frozen execution identity for one emergency exit.
    pub fn derive_emergency_exit(
        action_id: FederationBarkActionId,
        predecessor_operation_id: FederationOperationId,
        attempt: u32,
    ) -> Result<Self> {
        Self::derive_with_domain(
            BARK_EXIT_EXTERNAL_ID_DOMAIN,
            "Bark exit attempt must be non-zero",
            action_id,
            predecessor_operation_id,
            attempt,
        )
    }
}

/// CDK-owned deterministic locator for one Bark custody public key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FederationBarkVtxoLocator {
    /// Frozen v1 custody role. Only `1` is currently valid.
    pub role: u8,
    /// Consensus-allocated locator index.
    pub index: u32,
    /// Locator derivation format. Only `1` is currently valid.
    pub version: u16,
}

impl FederationBarkVtxoLocator {
    /// Construct the current VTXO-custody locator.
    #[must_use]
    pub const fn vtxo_custody(index: u32) -> Self {
        Self {
            role: 1,
            index,
            version: 1,
        }
    }

    pub(crate) fn validate(self) -> Result<()> {
        if self.role != 1 || self.version != 1 {
            return Err(invalid_bark("unsupported Bark VTXO locator"));
        }
        Ok(())
    }
}

impl fmt::Display for FederationBarkVtxoLocator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}:{}", self.role, self.index, self.version)
    }
}
