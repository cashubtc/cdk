use cdk_signatory::signatory::RotateKeyArguments;
use tracing::instrument;

use super::{
    CurrencyUnit, Id, KeySet, KeySetInfo, KeysResponse, KeysetResponse, Mint, MintKeySetInfo,
};
use crate::Error;

mod auth;

impl Mint {
    /// Retrieve the public keys of the active keyset for distribution to wallet
    /// clients
    #[instrument(skip(self))]
    pub fn keyset_pubkeys(&self, keyset_id: &Id) -> Result<KeysResponse, Error> {
        self.keysets
            .load()
            .iter()
            .find(|keyset| &keyset.id == keyset_id)
            .ok_or(Error::UnknownKeySet)
            .map(|key| KeysResponse {
                keysets: vec![key.into()],
            })
    }

    /// Retrieve the public keys of the active keyset for distribution to wallet
    /// clients
    #[instrument(skip_all)]
    pub fn pubkeys(&self) -> KeysResponse {
        KeysResponse {
            keysets: self
                .keysets
                .load()
                .iter()
                .filter(|keyset| keyset.active && keyset.unit != CurrencyUnit::Auth)
                .map(|key| key.into())
                .collect::<Vec<_>>(),
        }
    }

    /// Return a list of all supported keysets
    #[instrument(skip_all)]
    pub fn keysets(&self) -> KeysetResponse {
        KeysetResponse {
            keysets: self
                .keysets
                .load()
                .iter()
                .filter(|k| k.unit != CurrencyUnit::Auth)
                .map(|k| KeySetInfo {
                    id: k.id,
                    unit: k.unit.clone(),
                    active: k.active,
                    input_fee_ppk: k.input_fee_ppk,
                    final_expiry: k.final_expiry,
                })
                .collect(),
        }
    }

    /// Get keysets
    #[instrument(skip(self))]
    pub fn keyset(&self, id: &Id) -> Option<KeySet> {
        self.keysets
            .load()
            .iter()
            .find(|key| &key.id == id)
            .map(|x| x.into())
    }

    /// Add current keyset to inactive keysets
    /// Generate new keyset
    #[instrument(skip(self))]
    pub async fn rotate_keyset(
        &self,
        unit: CurrencyUnit,
        amounts: Vec<u64>,
        input_fee_ppk: u64,
        use_keyset_v2: bool,
        final_expiry: Option<u64>,
    ) -> Result<MintKeySetInfo, Error> {
        let keyset_id_type = if use_keyset_v2 {
            cdk_common::nut02::KeySetVersion::Version01
        } else {
            cdk_common::nut02::KeySetVersion::Version00
        };
        self.rotate_keyset_by_version(unit, amounts, input_fee_ppk, keyset_id_type, final_expiry)
            .await
    }

    /// Add current keyset to inactive keysets and generate a new keyset
    /// with the specified keyset version.
    #[instrument(skip(self))]
    pub async fn rotate_keyset_by_version(
        &self,
        unit: CurrencyUnit,
        amounts: Vec<u64>,
        input_fee_ppk: u64,
        keyset_id_type: cdk_common::nut02::KeySetVersion,
        final_expiry: Option<u64>,
    ) -> Result<MintKeySetInfo, Error> {
        if unit != CurrencyUnit::Auth && self.localstore.firehose_registration().await?.is_some() {
            return Err(Error::Custom(
                "An enrolled primary must stage keyset rotations".to_owned(),
            ));
        }
        let result = self
            .signatory
            .rotate_keyset(RotateKeyArguments {
                unit,
                amounts,
                input_fee_ppk,
                keyset_id_type,
                final_expiry,
            })
            .await?;

        self.refresh_rotated_keysets().await?;
        Ok(result.into())
    }

    /// Create an inactive v3 keyset for the nominees to enroll.
    pub async fn stage_delegated_keyset(
        &self,
        unit: CurrencyUnit,
        amounts: Vec<u64>,
        input_fee_ppk: u64,
        final_expiry: Option<u64>,
    ) -> Result<MintKeySetInfo, Error> {
        if unit != CurrencyUnit::Sat || self.localstore.firehose_registration().await?.is_none() {
            return Err(Error::Custom(
                "Staging requires a sat keyset on an enrolled primary".to_owned(),
            ));
        }
        let result = self
            .signatory
            .stage_keyset(RotateKeyArguments {
                unit,
                amounts,
                input_fee_ppk,
                keyset_id_type: cdk_common::KeySetVersion::Version02,
                final_expiry,
            })
            .await?;
        self.refresh_rotated_keysets().await?;
        Ok(result.into())
    }

    /// Activate a staged keyset once all nominees advertise it.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn activate_delegated_keyset(&self, id: Id) -> Result<MintKeySetInfo, Error> {
        let keyset = self.keyset(&id).ok_or(Error::UnknownKeySet)?;
        if id.get_version() != cdk_common::KeySetVersion::Version02
            || keyset.unit != CurrencyUnit::Sat
        {
            return Err(Error::DelegationKeyset);
        }
        self.check_nominee_coverage(id).await?;
        let result = self.signatory.activate_keyset(id).await?;
        self.refresh_rotated_keysets().await?;
        Ok(result.into())
    }

    async fn refresh_rotated_keysets(&self) -> Result<(), Error> {
        // Read the freshest snapshot and store it under the shared lock. The
        // subscription drain task writes the same ArcSwap; serializing the
        // read-then-store here keeps the last write the newest one, so a
        // concurrent rotation's snapshot can never be clobbered by a stale read.
        let _store = self.keyset_store_lock.lock().await;
        let new_keyset = self.signatory.keysets().await?;
        self.keysets.store(new_keyset.keysets.into());
        Ok(())
    }
}
