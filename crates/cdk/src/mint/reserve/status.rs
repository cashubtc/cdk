//! Read-only operator status for enrolled delegation roles.

use cdk_common::database::mint::MirrorCursor;
use cdk_common::mint_url::MintUrl;
use cdk_common::nutxx::SequenceRange;

use super::{delegate_key, Mint, OutPoint, Record, ReserveClaim, Transaction, PRIMARY};
use crate::Error;

impl Mint {
    /// Read the local primary reserve and each enrolled source's recovery status.
    ///
    /// This view is for operators. Mirror progress is a committed prefix and
    /// never authorizes recovery.
    pub async fn delegation_status(&self) -> Result<DelegationStatus, Error> {
        let primary = if let Some(enrollment) = self.firehose_enrollment().await? {
            let (reserve, reserve_admission_open) = match self.load_reserve(PRIMARY).await? {
                Some((record, _)) => (
                    Some(ReserveProgress::from_record(&record)?),
                    self.primary_reserve_admission_open(record).await,
                ),
                None => (None, false),
            };
            let latest = self
                .localstore
                .read_firehose(&[SequenceRange { from: 0, to: None }], 0)
                .await?
                .latest;
            Some(PrimaryDelegationStatus {
                issuer: enrollment.mint_url,
                latest,
                reserve,
                reserve_admission_open,
            })
        } else {
            None
        };
        let mut delegates = Vec::new();
        for (issuer, _) in self.localstore.delegation_sources().await? {
            let mirror = self.localstore.mirror_cursor(&issuer).await?;
            let reserve = self
                .load_reserve(&delegate_key(&issuer))
                .await?
                .map(|(record, _)| record);
            let claim = match &reserve {
                Some(record) => self.checked_claim(record).await,
                None => None,
            };
            let blocked_by = match &reserve {
                None => RecoveryBlock::ReserveNotEnrolled,
                Some(record) if record.fenced => RecoveryBlock::ReserveFenced,
                _ if mirror.suspended => RecoveryBlock::MirrorSuspended,
                _ if !mirror.bootstrapped => RecoveryBlock::MirrorNotBootstrapped,
                _ if !claim.as_ref().is_some_and(|claim| claim.confirmed) => {
                    RecoveryBlock::ClaimUnconfirmed
                }
                _ => RecoveryBlock::FinalStateUnverified,
            };
            delegates.push(DelegateRecoveryStatus {
                issuer,
                mirror,
                reserve: reserve
                    .as_ref()
                    .map(ReserveProgress::from_record)
                    .transpose()?,
                claim,
                blocked_by,
            });
        }
        Ok(DelegationStatus { primary, delegates })
    }
}

/// Local status of the mint's enrolled delegation roles.
#[derive(Debug)]
pub struct DelegationStatus {
    /// This mint's primary role, if enrolled.
    pub primary: Option<PrimaryDelegationStatus>,
    /// Primary mints for which this mint is an enrolled delegate.
    pub delegates: Vec<DelegateRecoveryStatus>,
}

/// Status of the local mint's primary role.
#[derive(Debug)]
pub struct PrimaryDelegationStatus {
    /// Issuer identity.
    pub issuer: MintUrl,
    /// Last committed feed sequence, or -1 for an empty feed.
    pub latest: i64,
    /// Tracked reserve, if enrolled.
    pub reserve: Option<ReserveProgress>,
    /// Whether the reserve currently permits primary operations.
    pub reserve_admission_open: bool,
}

/// Status of one issuer's recovery at the local mint.
#[derive(Debug)]
pub struct DelegateRecoveryStatus {
    /// Issuer identity.
    pub issuer: MintUrl,
    /// Durable progress reading the issuer's committed feed.
    pub mirror: MirrorCursor,
    /// Tracked reserve, if enrolled.
    pub reserve: Option<ReserveProgress>,
    /// This mint's recorded claim with current confirmation status.
    pub claim: Option<ReserveClaim>,
    /// First outstanding prerequisite for recovery.
    pub blocked_by: RecoveryBlock,
}

/// Progress tracking a Bitcoin reserve.
#[derive(Debug)]
pub struct ReserveProgress {
    /// Last tracked funding or renewal output.
    pub outpoint: OutPoint,
    /// Height of the block containing the tracked output.
    pub height: u64,
    /// Transaction prepared for renewal or claim, if any.
    pub prepared_txid: Option<bitcoin::Txid>,
    /// Whether the reserve is durably fenced.
    pub fenced: bool,
}

impl ReserveProgress {
    fn from_record(record: &Record) -> Result<Self, Error> {
        let anchor = record.current()?;
        Ok(Self {
            outpoint: anchor.outpoint,
            height: anchor.height,
            prepared_txid: record.prepared.as_ref().map(Transaction::compute_txid),
            fenced: record.fenced,
        })
    }
}

/// Outstanding prerequisite for live delegated recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryBlock {
    /// The delegate has no enrolled reserve for this issuer.
    ReserveNotEnrolled,
    /// This delegate's reserve path is fenced.
    ReserveFenced,
    /// The mirror encountered incompatible history.
    MirrorSuspended,
    /// Initial authenticated catch-up is incomplete.
    MirrorNotBootstrapped,
    /// No claim currently meets the confirmation policy.
    ClaimUnconfirmed,
    /// Authoritative final proof state has not been established.
    FinalStateUnverified,
}
