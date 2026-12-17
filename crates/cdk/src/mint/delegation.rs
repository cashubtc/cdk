//! Delegate discovery and access to enrolled public verification material.

use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::Settings;
use cdk_common::{Id, KeySet, ProofId, State};

use super::{firehose::proof_hash, Mint};
use crate::Error;

pub(super) mod redemption;
#[cfg(not(target_arch = "wasm32"))]
mod replication;
#[cfg(not(target_arch = "wasm32"))]
pub use replication::DelegateEnrollment;

impl Mint {
    pub(super) async fn delegation_settings(&self) -> Result<Option<Settings>, Error> {
        #[allow(unused_mut)]
        let mut primary = self.firehose_settings().await?;
        #[cfg(not(target_arch = "wasm32"))]
        if self.require_reserves && !self.has_primary_reserve().await? {
            primary = None;
        }
        let mut delegate_for = self.localstore.delegate_coverage().await?;
        for source in &mut delegate_for {
            source
                .keysets
                .retain(|id| self.get_keyset_info(id).is_none());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.require_reserves {
            let mut verified = Vec::new();
            for source in delegate_for {
                if self.has_delegate_reserve(&source.mint_url).await? {
                    verified.push(source);
                }
            }
            delegate_for = verified;
        }
        delegate_for.retain(|source| !source.keysets.is_empty());
        Ok(
            (primary.is_some() || !delegate_for.is_empty()).then(|| Settings {
                supported: true,
                reserves: primary.as_ref().map(|settings| settings.reserves.clone()),
                delegates: primary
                    .as_ref()
                    .map(|settings| settings.delegates.clone())
                    .unwrap_or_default(),
                firehose: primary.map(|settings| settings.firehose),
                delegate_for,
            }),
        )
    }

    /// Resolve a full foreign keyset ID to its enrolled issuer and public keys.
    ///
    /// This is verification material. Its presence grants no recovery authority.
    pub async fn delegated_keyset(&self, id: Id) -> Result<(MintUrl, KeySet), Error> {
        let (issuer, keyset) = self
            .localstore
            .delegated_keyset(id)
            .await?
            .filter(|_| self.get_keyset_info(&id).is_none())
            .ok_or(Error::DelegationKeyset)?;
        if keyset
            .final_expiry
            .is_some_and(|expiry| expiry < cdk_common::util::unix_time())
        {
            return Err(Error::ExpiredKeyset);
        }
        Ok((issuer, keyset))
    }

    /// Look up the state observed on an enrolled issuer's feed.
    ///
    /// This view does not include native proofs or foreign redemption reservations.
    pub async fn mirrored_proof_state(
        &self,
        issuer: &MintUrl,
        y: &ProofId,
    ) -> Result<Option<State>, Error> {
        Ok(self
            .localstore
            .mirrored_state(issuer, &proof_hash(&issuer.to_string(), y))
            .await?)
    }
}
