//! One confirmed Taproot reserve lineage per NUT-XX issuer.

use std::time::Duration;

use bitcoin::secp256k1::XOnlyPublicKey;
use bitcoin::{Address, Amount, BlockHash, Network, OutPoint, Transaction};
use bitcoincore_rpc::RpcApi;
use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::Delegate;
use cdk_common::CurrencyUnit;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::Mint;
use crate::Error;

mod chain;
mod status;

use self::chain::{nominee, rpc_error, Core, Policy};
pub use self::status::{
    DelegateRecoveryStatus, DelegationStatus, PrimaryDelegationStatus, RecoveryBlock,
    ReserveProgress,
};

const NAMESPACE: &str = "delegation";
const RESERVES: &str = "reserve";
const PRIMARY: &str = "primary";
const POLL: Duration = Duration::from_secs(2);

/// Connection to the Bitcoin Core node used for reserve tracking.
#[derive(Clone)]
pub struct ReserveBitcoinRpc(Core);

impl std::fmt::Debug for ReserveBitcoinRpc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReserveBitcoinRpc").finish_non_exhaustive()
    }
}

impl ReserveBitcoinRpc {
    /// Connect using the mint's existing Bitcoin RPC credentials and confirmation policy.
    pub fn new(
        host: &str,
        port: u16,
        username: String,
        password: String,
        confirmations: u32,
    ) -> Result<Self, Error> {
        let mut url =
            url::Url::parse("http://127.0.0.1").map_err(|_| invalid("Invalid Bitcoin RPC URL"))?;
        url.set_host(Some(host))
            .map_err(|_| invalid("Invalid Bitcoin RPC host"))?;
        url.set_port(Some(port))
            .map_err(|_| invalid("Invalid Bitcoin RPC port"))?;
        Core::new(url, username, password, confirmations).map(Self)
    }
}

/// Local signing role in the enrolled reserve.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReserveRole {
    /// Renew the tracked output using the Taproot key path.
    Primary,
    /// Claim the tracked output using the nominee's CSV path.
    Delegate {
        /// Enrolled URL of this mint.
        mint_url: MintUrl,
        /// Address controlled by this mint's dedicated descriptor wallet.
        destination: String,
    },
}

/// Immutable Bitcoin policy and local descriptor wallet for an issuer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReserveEnrollment {
    /// Issuer that is backed by this output.
    pub issuer: MintUrl,
    /// Bitcoin network holding the reserve.
    pub network: Network,
    /// Confirmed outpoint where tracking starts.
    pub funding: OutPoint,
    /// The primary's immediate key-path public key.
    pub internal_key: XOnlyPublicKey,
    /// Ordered CSV nominees.
    pub delegates: Vec<Delegate>,
    /// Name of the locally loaded Bitcoin Core descriptor wallet.
    pub wallet: String,
    /// Local role and claim destination.
    pub role: ReserveRole,
}

impl ReserveEnrollment {
    /// Derive the address to fund from the complete agreed Taproot policy.
    pub fn address(&self) -> Result<Address, Error> {
        let policy = Policy::new(self)?;
        Address::from_script(&policy.script, self.network)
            .map_err(|_| invalid("Invalid reserve address"))
    }

    fn key(&self) -> String {
        match self.role {
            ReserveRole::Primary => PRIMARY.to_owned(),
            ReserveRole::Delegate { .. } => delegate_key(&self.issuer),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Anchor {
    outpoint: OutPoint,
    height: u64,
    hash: BlockHash,
    value: Amount,
}

/// Reserve revision validated against Bitcoin Core immediately before admission.
pub(super) struct ReserveAdmission(Option<Vec<u8>>);

impl ReserveAdmission {
    pub(super) async fn lock(
        self,
        tx: &mut cdk_common::database::mint::DynMintTransaction,
    ) -> Result<(), Error> {
        if let Some(revision) = self.0 {
            if !tx
                .kv_write_if_equals(NAMESPACE, RESERVES, PRIMARY, &revision, &revision)
                .await?
            {
                return Err(Error::DelegationInactive);
            }
        }
        Ok(())
    }
}

/// Confirmed net proceeds of the one recorded reserve claim.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ReserveClaim {
    /// Confirmed output paid to the enrolled wallet.
    pub outpoint: OutPoint,
    /// The amount received after transaction fees.
    pub amount_sat: u64,
    /// Whether the claim currently meets the mint's confirmation policy.
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Record {
    enrollment: ReserveEnrollment,
    lineage: Vec<Anchor>,
    prepared: Option<Transaction>,
    claim: Option<ReserveClaim>,
    claim_block: Option<(u64, BlockHash)>,
    fenced: bool,
}

impl Record {
    fn current(&self) -> Result<&Anchor, Error> {
        self.lineage
            .last()
            .ok_or_else(|| invalid("Missing reserve anchor"))
    }

    fn delay(&self) -> Result<u16, Error> {
        let delegate = match &self.enrollment.role {
            ReserveRole::Primary => &self.enrollment.delegates[0],
            ReserveRole::Delegate { mint_url, .. } => {
                nominee(&self.enrollment.delegates, mint_url)?.1
            }
        };
        Ok(delegate.delay)
    }
}

pub(super) fn invalid(message: &str) -> Error {
    Error::Custom(message.to_owned())
}

impl Mint {
    /// Verify and persist the agreed Bitcoin reserve and signing wallet.
    pub async fn enroll_reserve(&self, enrollment: ReserveEnrollment) -> Result<(), Error> {
        let core = self
            .reserve_rpc
            .as_ref()
            .ok_or_else(|| invalid("Reserve requires the existing BDK Bitcoin RPC connection"))?;
        let key = enrollment.key();
        if let Some((stored, _)) = self.load_reserve(&key).await? {
            return if stored.enrollment == enrollment {
                Ok(())
            } else {
                Err(invalid("Reserve enrollment is immutable"))
            };
        }
        let (hints, nominees) = match &enrollment.role {
            ReserveRole::Primary => {
                let firehose = self
                    .firehose_enrollment()
                    .await?
                    .ok_or_else(|| invalid("Enroll the primary firehose first"))?;
                if firehose
                    .delegates
                    .iter()
                    .any(|entry| entry.feed_key.x_only_public_key() == enrollment.internal_key)
                {
                    return Err(invalid("Feed and reserve keys must be distinct"));
                }
                if firehose.mint_url != enrollment.issuer {
                    return Err(invalid("Reserve issuer differs from the firehose"));
                }
                (
                    firehose.reserve,
                    firehose
                        .delegates
                        .into_iter()
                        .map(|entry| entry.delegate)
                        .collect(),
                )
            }
            ReserveRole::Delegate { mint_url, .. } => {
                self.reserve_nomination(&enrollment.issuer, mint_url, enrollment.internal_key)
                    .await?
            }
        };
        if enrollment.wallet.is_empty() || enrollment.delegates != nominees {
            return Err(invalid(
                "Reserve nominees differ from the enrolled announcement",
            ));
        }
        let policy = Policy::new(&enrollment)?;
        if u32::from(enrollment.delegates[0].delay) < core.0.confirmations.saturating_mul(2) {
            return Err(invalid(
                "Earliest reserve delay must allow renewal to reach the confirmation depth",
            ));
        }
        let core = core.0.clone();
        let record = bitcoin_task(move || {
            core.verify_hints(&enrollment, &hints)?;
            let anchor = core.funding(&enrollment, &policy)?;
            core.signed_spend(&enrollment, &policy, &anchor)?;
            Ok(Record {
                enrollment,
                lineage: vec![anchor],
                prepared: None,
                claim: None,
                claim_block: None,
                fenced: false,
            })
        })
        .await?;
        let funding = record.enrollment.funding.to_string().replace(':', "_");
        let owner = format!("{}_{}", record.enrollment.network, funding);
        let mut tx = self.localstore.begin_transaction().await?;
        if !tx
            .kv_write_if_absent(NAMESPACE, "funding", &owner, key.as_bytes())
            .await?
        {
            return Err(invalid("This funding output is already enrolled"));
        }
        if !tx
            .kv_write_if_absent(NAMESPACE, RESERVES, &key, &serde_json::to_vec(&record)?)
            .await?
        {
            return Err(invalid("Reserve enrollment changed concurrently"));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Read the reserve's recorded claim, including its last observed confirmation status.
    pub async fn reserve_claim(&self, issuer: &MintUrl) -> Result<Option<ReserveClaim>, Error> {
        let Some((record, _)) = self.load_reserve(&delegate_key(issuer)).await? else {
            return Ok(None);
        };
        Ok(self.checked_claim(&record).await)
    }

    async fn checked_claim(&self, record: &Record) -> Option<ReserveClaim> {
        let mut claim = record.claim.clone()?;
        let network = record.enrollment.network;
        if let (Some(rpc), Some((height, hash)), false, true) = (
            &self.reserve_rpc,
            record.claim_block,
            record.fenced,
            claim.confirmed,
        ) {
            let core = rpc.0.clone();
            claim.confirmed = bitcoin_task(move || {
                let tip = core.tip(network)?;
                Ok(core.is_active(height, hash)?
                    && tip.blocks + 1 >= height + u64::from(core.confirmations)
                    && core.node.get_best_block_hash().map_err(rpc_error)? == tip.best_block_hash)
            })
            .await
            .unwrap_or(false);
        } else {
            claim.confirmed = false;
        }
        Some(claim)
    }

    pub(super) async fn has_delegate_reserve(&self, issuer: &MintUrl) -> Result<bool, Error> {
        Ok(self
            .load_reserve(&delegate_key(issuer))
            .await?
            .is_some_and(|(record, _)| !record.fenced))
    }

    pub(super) async fn has_primary_reserve(&self) -> Result<bool, Error> {
        Ok(self.load_reserve(PRIMARY).await?.is_some())
    }

    async fn load_reserve(&self, key: &str) -> Result<Option<(Record, Vec<u8>)>, Error> {
        self.localstore
            .kv_read(NAMESPACE, RESERVES, key)
            .await?
            .map(|bytes| Ok((serde_json::from_slice(&bytes)?, bytes)))
            .transpose()
    }

    async fn replace_reserve(&self, key: &str, old: &[u8], record: &Record) -> Result<bool, Error> {
        let mut tx = self.localstore.begin_transaction().await?;
        let updated = tx
            .kv_write_if_equals(NAMESPACE, RESERVES, key, old, &serde_json::to_vec(record)?)
            .await?;
        tx.commit().await?;
        Ok(updated)
    }

    pub(in crate::mint) async fn run_reserves(&self, shutdown: CancellationToken) {
        let Some(rpc) = &self.reserve_rpc else { return };
        let mut interval = tokio::time::interval(POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = interval.tick() => {
                    if let Err(error) = self.sync_reserves(&rpc.0, &shutdown).await {
                        tracing::warn!(%error, "Reserve synchronization will retry");
                    }
                }
            }
        }
    }

    async fn sync_reserves(&self, rpc: &Core, shutdown: &CancellationToken) -> Result<(), Error> {
        let keys = self.localstore.kv_list(NAMESPACE, RESERVES).await?;
        for key in keys {
            if shutdown.is_cancelled() {
                break;
            }
            if let Err(error) = self.sync_reserve(&key, rpc, shutdown.clone()).await {
                tracing::warn!(%error, "Reserve synchronization failed");
            }
        }
        Ok(())
    }

    async fn sync_reserve(
        &self,
        key: &str,
        rpc: &Core,
        shutdown: CancellationToken,
    ) -> Result<(), Error> {
        let Some((record, previous)) = self.load_reserve(key).await? else {
            return Ok(());
        };
        if record.fenced {
            return Ok(());
        }
        let core = rpc.clone();
        let (updated, broadcast) = bitcoin_task(move || reconcile(&core, record, shutdown)).await?;
        if updated.fenced {
            return self.persist_fence(key).await;
        }
        if serde_json::to_vec(&updated)? != previous
            && !self.replace_reserve(key, &previous, &updated).await?
        {
            return Ok(());
        }
        if let Some(transaction) = broadcast {
            let core = rpc.clone();
            bitcoin_task(move || {
                match core.node.send_raw_transaction(&transaction) {
                    Ok(_) => {}
                    Err(error) => {
                        // The persisted transaction remains the retry candidate
                        // whether the node accepted the request or not.
                        tracing::debug!(%error, txid = %transaction.compute_txid(), "Reserve broadcast will be checked on the next sync");
                    }
                }
                Ok(())
            }).await?;
        }
        Ok(())
    }

    async fn persist_fence(&self, key: &str) -> Result<(), Error> {
        while let Some((mut current, previous)) = self.load_reserve(key).await? {
            if current.fenced {
                break;
            }
            current.fenced = true;
            if let Some(claim) = &mut current.claim {
                claim.confirmed = false;
            }
            if self.replace_reserve(key, &previous, &current).await? {
                break;
            }
        }
        Ok(())
    }

    pub(super) async fn check_reserve_authority(
        &self,
        unit: &CurrencyUnit,
    ) -> Result<ReserveAdmission, Error> {
        if *unit != CurrencyUnit::Sat {
            return Ok(ReserveAdmission(None));
        }
        let Some((record, previous)) = self.load_reserve(PRIMARY).await? else {
            if self.require_reserves && self.localstore.firehose_registration().await?.is_some() {
                return Err(Error::DelegationInactive);
            }
            return Ok(ReserveAdmission(None));
        };
        if self.primary_reserve_admission_open(record).await {
            Ok(ReserveAdmission(Some(previous)))
        } else {
            Err(Error::DelegationInactive)
        }
    }

    async fn primary_reserve_admission_open(&self, record: Record) -> bool {
        let Some(rpc) = &self.reserve_rpc else {
            return false;
        };
        if record.fenced {
            return false;
        }
        let core = rpc.0.clone();
        bitcoin_task(move || {
            let anchor = record.current()?;
            let tip = core.tip(record.enrollment.network)?;
            let confirmations = u64::from(core.confirmations);
            let maturity = anchor.height + u64::from(record.delay()?);
            if tip.blocks + confirmations >= maturity
                || !core.is_active(anchor.height, anchor.hash)?
            {
                return Ok(false);
            }
            #[derive(Deserialize)]
            struct WalletInfo {
                private_keys_enabled: bool,
                unlocked_until: Option<u64>,
            }
            let wallet: WalletInfo = core
                .wallet(&record.enrollment.wallet)?
                .call("getwalletinfo", &[])
                .map_err(rpc_error)?;
            if !wallet.private_keys_enabled
                || wallet
                    .unlocked_until
                    .is_some_and(|until| until <= cdk_common::util::unix_time())
            {
                return Ok(false);
            }
            let utxo = core
                .node
                .get_tx_out(&anchor.outpoint.txid, anchor.outpoint.vout, Some(false))
                .map_err(rpc_error)?;
            Ok(utxo.is_some_and(|utxo| {
                utxo.bestblock == tip.best_block_hash
                    && u64::from(utxo.confirmations) >= confirmations
                    && anchor.height + u64::from(utxo.confirmations) == tip.blocks + 1
            }) && core.node.get_best_block_hash().map_err(rpc_error)? == tip.best_block_hash)
        })
        .await
        .unwrap_or(false)
    }
}

fn delegate_key(issuer: &MintUrl) -> String {
    let hash = cdk_common::util::tagged_hash::tagged_hash(
        "Cashu_DelegationReserve",
        issuer.to_string().as_bytes(),
    );
    cdk_common::util::hex::encode(hash)
}

async fn bitcoin_task<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| invalid("Reserve Bitcoin worker stopped"))?
}

fn reconcile(
    core: &Core,
    mut record: Record,
    shutdown: CancellationToken,
) -> Result<(Record, Option<Transaction>), Error> {
    let policy = Policy::new(&record.enrollment)?;
    let tip = core.tip(record.enrollment.network)?;
    // Once the tracked claim is on the active chain its block suffices for
    // confirmation updates. Rescan the lineage only if that block changes.
    if let (Some(claim), Some((height, hash))) = (&mut record.claim, record.claim_block) {
        if core.is_active(height, hash)? {
            claim.confirmed = tip.blocks + 1 >= height + u64::from(core.confirmations);
            return Ok((record, None));
        }
    }
    while !core.is_active(record.current()?.height, record.current()?.hash)? {
        if record.lineage.len() == 1 {
            if let Some(claim) = &mut record.claim {
                claim.confirmed = false;
            }
            return Ok((record, None));
        }
        record.lineage.pop();
    }

    loop {
        let anchor = record.current()?.clone();
        let utxo = core
            .node
            .get_tx_out(&anchor.outpoint.txid, anchor.outpoint.vout, Some(false))
            .map_err(rpc_error)?;
        if let Some(utxo) = utxo {
            if utxo.bestblock != tip.best_block_hash {
                return Err(invalid("Bitcoin tip changed during reserve sync"));
            }
            break;
        }
        let (spend, height, hash) = core.confirmed_spend(&anchor, &tip, &shutdown)?;
        let input = spend
            .input
            .iter()
            .find(|input| input.previous_output == anchor.outpoint)
            .ok_or_else(|| invalid("Missing input for the tracked reserve"))?;
        let txid = spend.compute_txid();
        let mut successors = spend
            .output
            .iter()
            .enumerate()
            .filter(|(_, output)| output.script_pubkey == policy.script);
        if let (true, Some((index, next)), None) = (
            input.witness.len() == 1,
            successors.next(),
            successors.next(),
        ) {
            if record.claim.is_some() {
                record.fenced = true;
                if let Some(claim) = &mut record.claim {
                    claim.confirmed = false;
                }
                return Ok((record, None));
            }
            if tip.blocks + 1 - height < u64::from(core.confirmations) {
                return Ok((record, None));
            }
            record.lineage.push(Anchor {
                outpoint: OutPoint::new(
                    txid,
                    u32::try_from(index).map_err(|_| invalid("Invalid reserve successor index"))?,
                ),
                height,
                hash,
                value: next.value,
            });
            record.prepared = None;
            continue;
        }
        if matches!(record.enrollment.role, ReserveRole::Delegate { .. })
            && record
                .prepared
                .as_ref()
                .is_some_and(|prepared| prepared == &spend)
        {
            let claim = ReserveClaim {
                outpoint: OutPoint::new(txid, 0),
                amount_sat: spend.output[0].value.to_sat(),
                confirmed: tip.blocks + 1 - height >= u64::from(core.confirmations),
            };
            record.claim = Some(claim);
            record.claim_block = Some((height, hash));
        } else {
            record.fenced = true;
            if let Some(claim) = &mut record.claim {
                claim.confirmed = false;
            }
        }
        return Ok((record, None));
    }

    if let Some(claim) = &mut record.claim {
        claim.confirmed = false;
    }
    let anchor = record.current()?;
    let delay = u64::from(record.delay()?);
    let age = tip.blocks + 1 - anchor.height;
    let eligible = match record.enrollment.role {
        ReserveRole::Primary => age >= (delay / 2).max(1) && age < delay,
        ReserveRole::Delegate { .. } => {
            record.enrollment.network == Network::Regtest && age >= delay
        }
    };
    if !eligible {
        return Ok((record, None));
    }
    let prepared_for_current = record
        .prepared
        .as_ref()
        .is_some_and(|tx| tx.input[0].previous_output == anchor.outpoint);
    // A reorg can restore an earlier output. Keep the original claim and
    // rebroadcast it only when its own input is current again.
    if record.claim.is_some() && !prepared_for_current {
        return Ok((record, None));
    }
    if !prepared_for_current {
        record.prepared =
            Some(core.signed_spend(&record.enrollment, &policy, record.current()?)?);
    }
    let transaction = record.prepared.clone();
    Ok((record, transaction))
}

#[cfg(test)]
mod tests;
