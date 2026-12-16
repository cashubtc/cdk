//! Keyset rotation: the one write path and the sweep that rotates on age.
//!
//! Separate from the parent module because every rotation here takes the global
//! keyset lock, while the signing path next door must never wait on it.
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::Duration;

use cdk_common::database::MintKeyDatabaseTransaction;
use cdk_common::mint::MintKeySetInfo;
use cdk_common::nuts::{CurrencyUnit, Id};
use cdk_common::util::unix_time;
use cdk_common::{database, Error, SECP256K1};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::DbSignatory;
use crate::common::{check_unit_string_collision, create_new_keyset, derivation_path_from_unit};
use crate::signatory::{RotateKeyArguments, SignatoryKeySet};

/// Longest gap between two auto-rotation checks. The loop polls at
/// `min(interval, MAX_TICK_INTERVAL)`, so an interval of days still wakes the
/// loop often, and a short interval is checked at its own rate. A keyset
/// rotates on the first check at or after its interval, so a rotation can be
/// one check late.
const MAX_TICK_INTERVAL: Duration = Duration::from_secs(120);

/// Time before the loop warns about the same keyset again. A keyset that the
/// sweep cannot rotate stays that way until an operator acts, and the cadence
/// of the loop is much too fast for a reminder.
const WARN_INTERVAL: Duration = Duration::from_secs(3600);

/// Compute `now + ttl_secs` while ensuring the resulting Unix timestamp fits
/// in `i64` (the SQL `BIGINT` storage type for `valid_to`).
fn compute_rolling_final_expiry(now: u64, ttl_secs: u64) -> Result<u64, Error> {
    now.checked_add(ttl_secs)
        .filter(|&ts| i64::try_from(ts).is_ok())
        .ok_or_else(|| Error::Custom("Keyset final_expiry timestamp overflow".to_string()))
}

/// Validate an optional keyset rotation interval and rolling `final_expiry` TTL.
///
/// Rejects TTL values whose `now + ttl` overflows `i64` (SQL `BIGINT` storage),
/// and rejects `ttl <= interval` (whole-second comparison) when both are
/// enabled (`>= 1s`).
pub fn validate_auto_rotation_config(
    interval: Option<Duration>,
    final_expiry_ttl: Option<Duration>,
) -> Result<(), Error> {
    let final_expiry_ttl = final_expiry_ttl.filter(|ttl| ttl.as_secs() > 0);
    if let Some(ttl) = final_expiry_ttl {
        let _ = compute_rolling_final_expiry(unix_time(), ttl.as_secs())?;
        if let Some(interval) = interval.filter(|interval| interval.as_secs() > 0) {
            if ttl.as_secs() <= interval.as_secs() {
                return Err(Error::Custom(format!(
                    "keyset_final_expiry_ttl ({}s) must be greater than keyset_rotation_interval ({}s)",
                    ttl.as_secs(),
                    interval.as_secs()
                )));
            }
        }
    }
    Ok(())
}

impl DbSignatory {
    /// Derive the replacement keyset for `args` and commit it on `tx`.
    ///
    /// The caller owns the prologue that takes the rotation lock, opens `tx` and
    /// reloads memory through it, because the age check of the sweep needs that
    /// committed state. This is the only path that writes a keyset to the
    /// database. The method takes `tx` by value, because the commit consumes it.
    ///
    /// The default amounts come from the in-memory active keyset, and the method
    /// uses them only when the caller gives none. The derivation index comes
    /// from `tx`, and not from memory, so two concurrent rotations on different
    /// instances cannot pick the same index.
    pub(super) async fn commit_rotation<'a>(
        &'a self,
        tx: Box<dyn MintKeyDatabaseTransaction<'a, database::Error> + Send + Sync + 'a>,
        args: RotateKeyArguments,
    ) -> Result<SignatoryKeySet, Error> {
        self.commit_rotation_checked(tx, args, None, false)
            .await?
            .ok_or(Error::ExpiredKeyset)
    }

    fn active_keyset_is_expired(&self, unit: &CurrencyUnit) -> bool {
        let keysets = self.keysets.load();
        keysets
            .active_by_unit
            .get(unit)
            .and_then(|id| keysets.by_id.get(id))
            .is_some_and(|(info, _)| info.is_expired())
    }

    /// Derive and commit a replacement keyset. Returns `Ok(None)` (rolling back
    /// `tx`) if `reject_expired_active` is set and the unit's current active
    /// keyset expired before commit.
    async fn commit_rotation_checked<'a>(
        &'a self,
        mut tx: Box<dyn MintKeyDatabaseTransaction<'a, database::Error> + Send + Sync + 'a>,
        args: RotateKeyArguments,
        final_expiry_ttl: Option<u64>,
        reject_expired_active: bool,
    ) -> Result<Option<SignatoryKeySet>, Error> {
        let default_amounts = {
            let keysets = self.keysets.load();
            keysets
                .active_by_unit
                .get(&args.unit)
                .and_then(|id| keysets.by_id.get(id))
                .map(|(info, _)| info.amounts.clone())
                .unwrap_or_default()
        };

        let path_index = tx.next_derivation_index(&args.unit).await?;

        if reject_expired_active && self.active_keyset_is_expired(&args.unit) {
            tx.rollback().await?;
            return Ok(None);
        }

        let derivation_path = match self.custom_paths.get(&args.unit) {
            Some(path) => path.clone(),
            None => derivation_path_from_unit(args.unit.clone(), path_index)
                .ok_or(Error::UnsupportedUnit)?,
        };

        let amounts = if args.amounts.is_empty() {
            if default_amounts.is_empty() {
                return Err(Error::Custom("Amounts cannot be empty".to_string()));
            }
            default_amounts
        } else {
            args.amounts
        };

        // Compute rolling expiry after all prologue awaits and reuse the same
        // `now` for `valid_from`. If this derivation path was already issued
        // (e.g. a pinned custom path), reject expired keys or inherit the
        // earliest existing expiry rather than assigning a conflicting one.
        let now = unix_time();
        let final_expiry = match final_expiry_ttl {
            Some(ttl) => {
                let resolved = {
                    let keysets = self.keysets.load();
                    let mut on_path = keysets.by_id.values().filter(|(existing, _)| {
                        existing.unit == args.unit && existing.derivation_path == derivation_path
                    });
                    let mut has_existing = false;
                    let mut expired = false;
                    let mut min_expiry: Option<u64> = None;
                    for (existing, _) in &mut on_path {
                        has_existing = true;
                        expired |= existing.is_expired();
                        if let Some(exp) = existing.final_expiry {
                            min_expiry = Some(min_expiry.map_or(exp, |m| m.min(exp)));
                        }
                    }
                    (has_existing, expired, min_expiry)
                };
                match resolved {
                    (_, true, _) => {
                        tx.rollback().await?;
                        return Err(Error::ExpiredKeyset);
                    }
                    (true, false, min_expiry) => min_expiry,
                    (false, false, _) => Some(compute_rolling_final_expiry(now, ttl)?),
                }
            }
            None => args.final_expiry,
        };

        let (keyset, mut info) = create_new_keyset(
            &SECP256K1,
            self.xpriv,
            derivation_path,
            Some(path_index),
            args.unit.clone(),
            &amounts,
            args.input_fee_ppk,
            final_expiry,
            args.keyset_id_type,
        );
        info.valid_from = now;

        // If `create_new_keyset` re-derived an existing keyset ID on a pinned
        // path, preserve that exact row's stored `final_expiry`.
        if final_expiry_ttl.is_some() {
            if let Some((existing, _)) = self.keysets.load().by_id.get(&info.id) {
                info.final_expiry = existing.final_expiry;
            }
        }

        let keysets = self.keysets_snapshot();
        check_unit_string_collision(keysets.keysets, &info)?;

        let id = info.id;

        tx.add_keyset_info(info.clone()).await?;
        tx.set_active_keyset(args.unit.clone(), id).await?;

        if reject_expired_active && self.active_keyset_is_expired(&args.unit) {
            tx.rollback().await?;
            return Ok(None);
        }
        if final_expiry_ttl.is_some() && info.is_expired() {
            tx.rollback().await?;
            return Err(Error::ExpiredKeyset);
        }

        tx.commit().await?;

        info.active = true;
        let signatory_keyset: SignatoryKeySet = (&(info, keyset)).into();

        // Refresh from the full database state rather than patching memory by
        // hand. This picks up any concurrent peer rotation too, and records the
        // keyset epoch we loaded, so the periodic refresh does not reload
        // again on its next tick. (Recording the epoch from a bare post-commit
        // read would be unsafe: it could already include a peer change this
        // instance has not loaded.)
        self.load_keys_from_db().await?;

        Ok(Some(signatory_keyset))
    }

    /// Rotate the keyset for `args` on startup using a rolling `final_expiry`
    /// TTL, returning `Ok(None)` without modifying storage if the unit's
    /// current active keyset has already expired under the rotation lock.
    pub async fn rotate_keyset_with_ttl(
        &self,
        args: RotateKeyArguments,
        final_expiry_ttl: Duration,
    ) -> Result<Option<SignatoryKeySet>, Error> {
        let ttl_secs = final_expiry_ttl.as_secs();
        if ttl_secs == 0 {
            return Err(Error::Custom(
                "Keyset final_expiry TTL must be at least 1 second".to_string(),
            ));
        }
        let _ = compute_rolling_final_expiry(unix_time(), ttl_secs)?;

        let _rotation = self.rotation_lock.lock().await;
        let mut tx = self.localstore.begin_transaction().await?;
        self.reload_from_tx(&mut *tx).await?;

        if self.active_keyset_is_expired(&args.unit) {
            tx.rollback().await?;
            return Ok(None);
        }

        self.commit_rotation_checked(tx, args, Some(ttl_secs), true)
            .await
    }

    /// Rotate the active keyset of `unit` when its valid age is at least
    /// `min_age`. `Ok(None)` means a peer rotated the unit first.
    ///
    /// The check runs under the global keyset lock, on the state that
    /// [`DbSignatory::reload_from_tx`] loaded through it, so the fresh
    /// `valid_from` of a peer rotation reads as not due. The replacement takes
    /// its shape from that same state and not from the snapshot of the sweep: a
    /// peer reactivation at boot, or a manual rotation, can move the active
    /// pointer to another keyset that is also old enough.
    async fn rotate_if_due(
        &self,
        unit: &CurrencyUnit,
        min_age: u64,
        final_expiry_ttl: Option<u64>,
    ) -> Result<Option<Id>, Error> {
        let _rotation = self.rotation_lock.lock().await;

        let mut tx = self.localstore.begin_transaction().await?;
        self.reload_from_tx(&mut *tx).await?;

        let now = unix_time();
        let Some(active) = self.due_active_keyset(unit, now, min_age) else {
            tx.rollback().await?;
            return Ok(None);
        };

        // The amounts stay unset, so `commit_rotation` reads them from the same
        // committed state as the rest of the shape.
        let args = RotateKeyArguments {
            unit: unit.clone(),
            amounts: vec![],
            input_fee_ppk: active.input_fee_ppk,
            keyset_id_type: active.id.get_version(),
            final_expiry: active.final_expiry,
        };

        Ok(self
            .commit_rotation_checked(tx, args, final_expiry_ttl, true)
            .await?
            .map(|replacement| replacement.id))
    }

    /// Whether `id` is due for a warning. The method records `now` when it is.
    fn should_report(&self, id: Id, now: u64) -> bool {
        let mut warned = self.warned_at.lock();
        match warned.get(&id) {
            Some(last) if now.saturating_sub(*last) < WARN_INTERVAL.as_secs() => false,
            _ => {
                warned.insert(id, now);
                true
            }
        }
    }

    /// Why the sweep cannot rotate `info`, or `None` when it can.
    ///
    /// An expired keyset is one of these: without a rolling `final_expiry` TTL,
    /// its replacement inherits an expiry in the past, so the replacement is
    /// expired at birth; even with a rolling TTL, expiry is treated as the
    /// operator's shutdown signal and auto-rotation does not revive an expired
    /// active keyset.
    fn skip_reason(&self, info: &MintKeySetInfo, final_expiry_ttl: Option<u64>) -> Option<String> {
        if info.is_expired() {
            return Some(match final_expiry_ttl {
                Some(_) => "the keyset is expired; auto-rotation does not revive expired keysets"
                    .to_string(),
                None => {
                    "the keyset is expired, so its replacement would be expired too".to_string()
                }
            });
        }

        if info.amounts.is_empty() {
            return Some("the keyset carries no amounts".to_string());
        }

        self.custom_paths.get(&info.unit).map(|path| {
            format!(
                "the unit is pinned to custom derivation path {path}, which re-derives the keys \
                 it already has"
            )
        })
    }

    /// Active keysets with a valid age of at least `max_age`, in unit order, so
    /// a sweep is deterministic.
    ///
    /// The read takes no lock and comes from the in-memory snapshot. That
    /// snapshot only lags the database, so it can report too many due keysets,
    /// but it can never report too few. [`Self::rotate_if_due`] does the
    /// authoritative check again under the global keyset lock.
    ///
    /// A due keyset that the sweep cannot rotate is skipped and reported. Only
    /// an explicit rotation makes such a unit serve again.
    fn due_keysets(
        &self,
        now: u64,
        max_age: u64,
        final_expiry_ttl: Option<u64>,
    ) -> Vec<MintKeySetInfo> {
        let keysets = self.keysets.load();
        self.warned_at
            .lock()
            .retain(|id, _| keysets.active_by_unit.values().any(|active| active == id));

        let mut due: Vec<MintKeySetInfo> = keysets
            .active_by_unit
            .values()
            .filter_map(|id| keysets.by_id.get(id).map(|(info, _)| info))
            .filter(|info| now.saturating_sub(info.valid_from) >= max_age)
            .filter(|info| match self.skip_reason(info, final_expiry_ttl) {
                None => true,
                Some(reason) => {
                    if self.should_report(info.id, now) {
                        tracing::warn!(
                            "Keyset {} for unit {} is active and older than the rotation \
                             interval, but it is not rotated automatically, because {}. Rotate \
                             the unit explicitly, or remove the cause.",
                            info.id,
                            info.unit,
                            reason
                        );
                    }
                    false
                }
            })
            .cloned()
            .collect();

        due.sort_by(|a, b| a.unit.cmp(&b.unit));
        due
    }

    /// The active keyset of the unit when its valid age is at least `min_age`
    /// and it is not expired.
    ///
    /// The method returns the keyset and not a bool, so the caller takes the
    /// shape of the replacement from committed state.
    fn due_active_keyset(
        &self,
        unit: &CurrencyUnit,
        now: u64,
        min_age: u64,
    ) -> Option<MintKeySetInfo> {
        let keysets = self.keysets.load();
        keysets
            .active_by_unit
            .get(unit)
            .and_then(|id| keysets.by_id.get(id))
            .map(|(info, _)| info)
            .filter(|info| now.saturating_sub(info.valid_from) >= min_age)
            .filter(|info| !info.is_expired())
            .cloned()
    }

    #[cfg(test)]
    async fn rotate_aged_keysets(&self, max_age: Duration, final_expiry_ttl: Option<Duration>) {
        let mut backoff_until = HashMap::new();
        self.rotate_aged_keysets_with_backoff(max_age, final_expiry_ttl, &mut backoff_until)
            .await;
    }

    /// Rotate every active keyset with a valid age of at least `max_age`.
    ///
    /// Covers every unit with an active keyset (including removed units and
    /// `CurrencyUnit::Auth`). Each unit rotates in its own transaction so one
    /// failure does not block others; failed keysets enter bounded retry backoff.
    async fn rotate_aged_keysets_with_backoff(
        &self,
        max_age: Duration,
        final_expiry_ttl: Option<Duration>,
        backoff_until: &mut HashMap<Id, Instant>,
    ) {
        let retry_backoff = max_age.min(MAX_TICK_INTERVAL);
        let max_age = max_age.as_secs();
        let final_expiry_ttl = final_expiry_ttl
            .map(|ttl| ttl.as_secs())
            .filter(|&ttl| ttl > 0);
        let now = unix_time();
        let now_instant = Instant::now();

        {
            let keysets = self.keysets.load();
            backoff_until.retain(|id, until| {
                *until > now_instant && keysets.active_by_unit.values().any(|active| active == id)
            });
        }

        for info in self.due_keysets(now, max_age, final_expiry_ttl) {
            if backoff_until
                .get(&info.id)
                .is_some_and(|&until| until > now_instant)
            {
                continue;
            }

            let active_age = now.saturating_sub(info.valid_from);
            tracing::debug!(
                "Auto-rotating keyset {} for unit {} (active for {}s, interval {}s)",
                info.id,
                info.unit,
                active_age,
                max_age
            );

            match self
                .rotate_if_due(&info.unit, max_age, final_expiry_ttl)
                .await
            {
                Ok(Some(replacement)) => {
                    backoff_until.remove(&info.id);
                    tracing::info!(
                        "Auto-rotated keyset {} for unit {} into keyset {}",
                        info.id,
                        info.unit,
                        replacement
                    );
                }
                Ok(None) => {
                    if self.keysets.load().active_by_unit.get(&info.unit) == Some(&info.id) {
                        backoff_until.insert(info.id, Instant::now() + retry_backoff);
                    }
                    tracing::debug!(
                        "Keyset {} for unit {} was rotated by a peer or became ineligible before this sweep reached it",
                        info.id,
                        info.unit
                    );
                }
                Err(err) => {
                    backoff_until.insert(info.id, Instant::now() + retry_backoff);
                    if self.should_report(info.id, now) {
                        tracing::warn!(
                            "Automatic rotation of keyset {} for unit {} failed: {}",
                            info.id,
                            info.unit,
                            err
                        );
                    }
                }
            }
        }
    }

    /// Spawn the background task for keyset auto-rotation, inheriting each
    /// active keyset's `final_expiry` verbatim.
    ///
    /// To configure a rolling `final_expiry` TTL, use
    /// [`Self::spawn_auto_rotation_with_final_expiry`].
    pub fn spawn_auto_rotation<S>(
        self: &Arc<Self>,
        interval: Option<Duration>,
        shutdown: S,
    ) -> Option<JoinHandle<()>>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        self.spawn_auto_rotation_with_final_expiry(interval, None, shutdown)
            .ok()
            .flatten()
    }

    /// Like [`Self::spawn_auto_rotation`], with an optional rolling NUT-02
    /// `final_expiry` TTL (`Some(now + ttl)` when `>= 1s`).
    ///
    /// Rejects overflowing TTLs and `final_expiry_ttl <= interval` when both
    /// are enabled.
    pub fn spawn_auto_rotation_with_final_expiry<S>(
        self: &Arc<Self>,
        interval: Option<Duration>,
        final_expiry_ttl: Option<Duration>,
        shutdown: S,
    ) -> Result<Option<JoinHandle<()>>, Error>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        validate_auto_rotation_config(interval, final_expiry_ttl)?;

        let interval = match interval {
            Some(interval) if interval.as_secs() > 0 => interval,
            _ => return Ok(None),
        };
        let final_expiry_ttl = final_expiry_ttl.filter(|ttl| ttl.as_secs() > 0);

        match final_expiry_ttl {
            Some(ttl) => tracing::info!(
                "Keyset auto-rotation enabled, interval {}s, final_expiry TTL {}s",
                interval.as_secs(),
                ttl.as_secs()
            ),
            None => tracing::info!(
                "Keyset auto-rotation enabled, interval {}s",
                interval.as_secs()
            ),
        }

        let weak = Arc::downgrade(self);
        Ok(Some(tokio::spawn(async move {
            Self::auto_rotation_loop(weak, interval, final_expiry_ttl, shutdown).await;
        })))
    }

    /// How long the auto-rotation loop should sleep before its next sweep.
    ///
    /// Normally the loop polls at `interval.min(MAX_TICK_INTERVAL)`. When an
    /// active, non-skipped keyset will reach `interval` (or its retry backoff
    /// deadline) sooner than that cap — including `0s` if another unit crossed
    /// `interval` while an earlier write was in flight — sleep only until that
    /// moment so a tight `final_expiry` TTL cannot expire between two
    /// `MAX_TICK_INTERVAL` polls. Failed keysets stay gated by `backoff_until`
    /// in both the sleep calculation and the next sweep.
    fn next_rotation_sleep(
        &self,
        now_unix: u64,
        now_instant: Instant,
        interval: Duration,
        final_expiry_ttl: Option<Duration>,
        backoff_until: &HashMap<Id, Instant>,
    ) -> Duration {
        let base_sleep = interval.min(MAX_TICK_INTERVAL);
        let max_age = interval.as_secs();
        let ttl_secs = final_expiry_ttl
            .map(|ttl| ttl.as_secs())
            .filter(|&ttl| ttl > 0);
        let keysets = self.keysets.load();

        let soonest_wait = keysets
            .active_by_unit
            .values()
            .filter_map(|id| keysets.by_id.get(id).map(|(info, _)| info))
            .filter(|info| self.skip_reason(info, ttl_secs).is_none())
            .map(|info| match backoff_until.get(&info.id) {
                Some(&until) => until.saturating_duration_since(now_instant),
                None => {
                    let due_at = info.valid_from.saturating_add(max_age);
                    Duration::from_secs(due_at.saturating_sub(now_unix))
                }
            })
            .min();

        match soonest_wait {
            Some(wait) => wait.min(base_sleep),
            None => base_sleep,
        }
    }

    /// Run an initial sweep on startup (unless `shutdown` is already resolved),
    /// then sleep until the next active keyset becomes due (capped at
    /// `interval.min(MAX_TICK_INTERVAL)`).
    ///
    /// The sleep is a minimum gap between two checks and not a schedule to
    /// catch up on, because a sweep can block on the cross-process keyset lock
    /// for an unlimited time.
    ///
    /// The `select!` is biased, so a shutdown wins against an elapsed sleep and
    /// the loop does no more sweeps.
    async fn auto_rotation_loop<S>(
        weak: Weak<Self>,
        interval: Duration,
        final_expiry_ttl: Option<Duration>,
        shutdown: S,
    ) where
        S: Future<Output = ()> + Send + 'static,
    {
        tokio::pin!(shutdown);
        let mut backoff_until = HashMap::new();

        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                _ = std::future::ready(()) => {}
            }

            let Some(signatory) = weak.upgrade() else {
                break;
            };

            signatory
                .rotate_aged_keysets_with_backoff(interval, final_expiry_ttl, &mut backoff_until)
                .await;

            let sleep_for = signatory.next_rotation_sleep(
                unix_time(),
                Instant::now(),
                interval,
                final_expiry_ttl,
                &backoff_until,
            );
            drop(signatory);

            if !sleep_for.is_zero() {
                tokio::select! {
                    biased;
                    _ = &mut shutdown => break,
                    _ = tokio::time::sleep(sleep_for) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::collections::{HashMap, HashSet};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use bitcoin::bip32::DerivationPath;
    use cdk_common::database::{
        self, DbTransactionFinalizer, MintKeyDatabaseTransaction, MintKeysDatabase,
    };
    use cdk_common::util::unix_time;
    use cdk_sqlite::mint::MintSqliteDatabase;

    use super::*;
    use crate::signatory::{Signatory, SignatoryKeysets};

    #[tokio::test]
    async fn rotate_aged_keysets_respects_age() {
        let signatory = test_signatory(b"test-seed-for-aged-rotation").await;

        // Seed one keyset with an age of 120 seconds.
        let seeded = seed_aged_keyset(
            &signatory,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        // An interval above the age of the keyset keeps the keyset in place.
        signatory
            .rotate_aged_keysets(Duration::from_secs(600), None)
            .await;
        assert_eq!(
            memory_active_keyset_id(&signatory, &CurrencyUnit::Sat),
            Some(seeded),
            "keyset younger than the interval must not rotate"
        );

        // An interval below the age of the keyset makes it due, so it rotates.
        signatory
            .rotate_aged_keysets(Duration::from_secs(60), None)
            .await;
        assert_ne!(
            memory_active_keyset_id(&signatory, &CurrencyUnit::Sat),
            Some(seeded),
            "keyset at or past the interval must rotate"
        );
    }

    #[tokio::test]
    async fn spawn_auto_rotation_pushes_new_keyset() {
        let signatory = test_signatory(b"test-seed-for-auto-rotation").await;

        // Seed an active Sat keyset with an age, for the task to rotate.
        seed_aged_keyset(
            &signatory,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        let mut updates = signatory.subscribe_keysets().await.expect("subscribe");
        let before = updates.borrow_and_update().keysets.len();

        // The seeded keyset is older than this interval of one second, so the
        // initial sweep rotates it at once. Nothing asks the loop to stop.
        let _handle =
            signatory.spawn_auto_rotation(Some(Duration::from_secs(1)), std::future::pending());

        tokio::time::timeout(Duration::from_secs(5), updates.changed())
            .await
            .expect("auto rotation should push within timeout")
            .expect("keyset update");

        let after = updates.borrow_and_update().keysets.len();
        assert!(
            after > before,
            "auto rotation should add a keyset ({after} > {before})"
        );
    }

    /// An in-memory signatory with no keyset.
    async fn test_signatory(seed: &[u8]) -> Arc<DbSignatory> {
        let store = Arc::new(
            cdk_sqlite::mint::memory::empty()
                .await
                .expect("in-memory db"),
        );
        Arc::new(
            DbSignatory::new(store, seed, Default::default(), Default::default())
                .await
                .expect("DbSignatory::new"),
        )
    }

    /// Keys database around a real one. Counts transactions and can fail
    /// `set_active_keyset` for one chosen unit.
    struct FailUnitDb {
        inner: MintSqliteDatabase,
        fail_unit: Arc<Mutex<Option<CurrencyUnit>>>,
        transactions: Arc<AtomicUsize>,
    }

    impl FailUnitDb {
        async fn new() -> (
            Arc<Self>,
            Arc<Mutex<Option<CurrencyUnit>>>,
            Arc<AtomicUsize>,
        ) {
            let fail_unit = Arc::new(Mutex::new(None));
            let transactions = Arc::new(AtomicUsize::new(0));
            let db = Arc::new(Self {
                inner: cdk_sqlite::mint::memory::empty()
                    .await
                    .expect("in-memory db"),
                fail_unit: fail_unit.clone(),
                transactions: transactions.clone(),
            });
            (db, fail_unit, transactions)
        }
    }

    struct FailUnitTx<'a> {
        inner: Box<dyn MintKeyDatabaseTransaction<'a, database::Error> + Send + Sync + 'a>,
        fail_unit: Arc<Mutex<Option<CurrencyUnit>>>,
    }

    #[async_trait::async_trait]
    impl DbTransactionFinalizer for FailUnitTx<'_> {
        type Err = database::Error;

        async fn commit(self: Box<Self>) -> Result<(), Self::Err> {
            self.inner.commit().await
        }

        async fn rollback(self: Box<Self>) -> Result<(), Self::Err> {
            self.inner.rollback().await
        }
    }

    #[async_trait::async_trait]
    impl<'a> MintKeyDatabaseTransaction<'a, database::Error> for FailUnitTx<'a> {
        async fn set_active_keyset(
            &mut self,
            unit: CurrencyUnit,
            id: Id,
        ) -> Result<(), database::Error> {
            if self.fail_unit.lock().expect("lock").as_ref() == Some(&unit) {
                return Err(database::Error::Internal(
                    "simulated set_active_keyset failure".to_string(),
                ));
            }
            self.inner.set_active_keyset(unit, id).await
        }

        async fn add_keyset_info(&mut self, keyset: MintKeySetInfo) -> Result<(), database::Error> {
            self.inner.add_keyset_info(keyset).await
        }

        async fn next_derivation_index(
            &mut self,
            unit: &CurrencyUnit,
        ) -> Result<u32, database::Error> {
            self.inner.next_derivation_index(unit).await
        }

        async fn get_keyset_infos_by_unit(
            &mut self,
            unit: &CurrencyUnit,
        ) -> Result<Vec<MintKeySetInfo>, database::Error> {
            self.inner.get_keyset_infos_by_unit(unit).await
        }

        async fn get_active_keysets(
            &mut self,
        ) -> Result<HashMap<CurrencyUnit, Id>, database::Error> {
            self.inner.get_active_keysets().await
        }

        async fn get_keyset_infos(&mut self) -> Result<Vec<MintKeySetInfo>, database::Error> {
            self.inner.get_keyset_infos().await
        }

        async fn keysets_epoch(&mut self) -> Result<u64, database::Error> {
            self.inner.keysets_epoch().await
        }
    }

    #[async_trait::async_trait]
    impl MintKeysDatabase for FailUnitDb {
        type Err = database::Error;

        async fn begin_transaction<'a>(
            &'a self,
        ) -> Result<
            Box<dyn MintKeyDatabaseTransaction<'a, database::Error> + Send + Sync + 'a>,
            database::Error,
        > {
            self.transactions.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FailUnitTx {
                inner: self.inner.begin_transaction().await?,
                fail_unit: self.fail_unit.clone(),
            }))
        }

        async fn keysets_epoch(&self) -> Result<u64, Self::Err> {
            self.inner.keysets_epoch().await
        }
    }

    /// The one active keyset for `unit`. The function panics when there is
    /// none.
    async fn active_keyset(sig: &DbSignatory, unit: &CurrencyUnit) -> SignatoryKeySet {
        sig.keysets()
            .await
            .expect("keysets")
            .keysets
            .into_iter()
            .find(|k| k.active && &k.unit == unit)
            .expect("active keyset for unit")
    }

    /// The active keyset id of the unit from the database, not from the
    /// in-memory snapshot of the signatory. A keyset read needs a transaction,
    /// so this function opens one.
    async fn db_active_keyset_id(sig: &DbSignatory, unit: &CurrencyUnit) -> Option<Id> {
        let mut tx = sig.localstore.begin_transaction().await.expect("begin tx");
        let active = tx.get_active_keysets().await.expect("active keysets");
        tx.commit().await.expect("commit");
        active.get(unit).copied()
    }

    /// The active keyset id of the unit, as the signatory sees it now.
    fn memory_active_keyset_id(sig: &DbSignatory, unit: &CurrencyUnit) -> Option<Id> {
        sig.keysets.load().active_by_unit.get(unit).copied()
    }

    /// Every keyset id in the database, not from the in-memory snapshot.
    async fn db_keyset_ids(sig: &DbSignatory) -> HashSet<Id> {
        let mut tx = sig.localstore.begin_transaction().await.expect("begin tx");
        let infos = tx.get_keyset_infos().await.expect("keyset infos");
        tx.commit().await.expect("commit");
        infos.into_iter().map(|info| info.id).collect()
    }

    /// Seed an active keyset for `unit` with an explicit `valid_from` timestamp
    /// so tests can share one clock sample between seeding and assertions.
    #[allow(clippy::too_many_arguments)]
    async fn seed_keyset_with_valid_from(
        sig: &DbSignatory,
        unit: CurrencyUnit,
        amounts: &[u64],
        input_fee_ppk: u64,
        version: cdk_common::nut02::KeySetVersion,
        final_expiry: Option<u64>,
        valid_from: u64,
    ) -> Id {
        let derivation_path = derivation_path_from_unit(unit.clone(), 1).expect("derivation path");
        let (keyset, mut info) = create_new_keyset(
            &SECP256K1,
            sig.xpriv,
            derivation_path,
            Some(1),
            unit.clone(),
            amounts,
            input_fee_ppk,
            final_expiry,
            version,
        );
        info.valid_from = valid_from;
        let id = keyset.id;

        let mut tx = sig.localstore.begin_transaction().await.expect("begin tx");
        tx.add_keyset_info(info).await.expect("add keyset info");
        tx.set_active_keyset(unit, id)
            .await
            .expect("set active keyset");
        tx.commit().await.expect("commit");
        sig.load_keys_from_db().await.expect("reload");

        id
    }

    /// Seed an active keyset for `unit` with a `valid_from` that is `age`
    /// seconds in the past. `rotate_aged_keysets` then reads the keyset as due
    /// for every interval below `age`. The function returns the keyset id.
    async fn seed_aged_keyset(
        sig: &DbSignatory,
        unit: CurrencyUnit,
        amounts: &[u64],
        input_fee_ppk: u64,
        version: cdk_common::nut02::KeySetVersion,
        final_expiry: Option<u64>,
        age: u64,
    ) -> Id {
        seed_keyset_with_valid_from(
            sig,
            unit,
            amounts,
            input_fee_ppk,
            version,
            final_expiry,
            unix_time() - age,
        )
        .await
    }

    /// Move the `valid_from` of the active keyset for `unit` `age` seconds into
    /// the past, so the next `rotate_aged_keysets` reads it as due, then reload.
    /// This gives a second rotation after the first one made a keyset of age
    /// zero.
    async fn age_active_keyset(sig: &DbSignatory, unit: &CurrencyUnit, age: u64) {
        let mut tx = sig.localstore.begin_transaction().await.expect("begin tx");
        let active_id = *tx
            .get_active_keysets()
            .await
            .expect("active keysets")
            .get(unit)
            .expect("active keyset for unit");
        let mut info = tx
            .get_keyset_infos_by_unit(unit)
            .await
            .expect("keyset infos")
            .into_iter()
            .find(|info| info.id == active_id)
            .expect("keyset info present");
        info.valid_from = unix_time() - age;

        tx.add_keyset_info(info).await.expect("update keyset info");
        tx.commit().await.expect("commit");
        sig.load_keys_from_db().await.expect("reload");
    }

    async fn assert_rotation_preserves_metadata(version: cdk_common::nut02::KeySetVersion) {
        let sig = test_signatory(b"test-seed-preserve").await;
        let amounts = vec![1, 2, 4, 8, 16];
        let fee = 100;

        seed_aged_keyset(&sig, CurrencyUnit::Sat, &amounts, fee, version, None, 120).await;
        let original = active_keyset(&sig, &CurrencyUnit::Sat).await;

        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        let rotated = active_keyset(&sig, &CurrencyUnit::Sat).await;
        assert_ne!(rotated.id, original.id, "a new keyset must be created");
        assert_eq!(rotated.amounts, amounts, "amounts must be preserved");
        assert_eq!(rotated.input_fee_ppk, fee, "input fee must be preserved");
        assert_eq!(
            rotated.final_expiry, None,
            "a keyset without a final_expiry rotates into one without a final_expiry"
        );
        assert_eq!(
            rotated.id.get_version(),
            version,
            "keyset id version must be preserved"
        );
        assert_eq!(
            rotated.version,
            original.version + 1,
            "derivation index must increment on rotation"
        );
    }

    #[tokio::test]
    async fn auto_rotation_preserves_amounts_fee_and_version_v1() {
        assert_rotation_preserves_metadata(cdk_common::nut02::KeySetVersion::Version00).await;
    }

    #[tokio::test]
    async fn auto_rotation_preserves_amounts_fee_and_version_v2() {
        assert_rotation_preserves_metadata(cdk_common::nut02::KeySetVersion::Version01).await;
    }

    /// The replacement keeps the expiry of the retired keyset, so the builder
    /// gives a mint with a fixed `final_expiry` no other expiry at its next
    /// restart.
    #[tokio::test]
    async fn rotate_aged_keysets_inherits_final_expiry() {
        let sig = test_signatory(b"test-seed-final-expiry").await;
        let expiry = unix_time() + 10_000;

        seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            Some(expiry),
            100,
        )
        .await;

        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        let rotated = active_keyset(&sig, &CurrencyUnit::Sat).await;
        assert_eq!(
            rotated.final_expiry,
            Some(expiry),
            "the replacement keeps the expiry of the keyset it retires"
        );
    }

    async fn seed_v2(
        sig: &DbSignatory,
        unit: CurrencyUnit,
        final_expiry: Option<u64>,
        valid_from: u64,
    ) -> Id {
        seed_keyset_with_valid_from(
            sig,
            unit,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version01,
            final_expiry,
            valid_from,
        )
        .await
    }

    async fn run_loop_until<F, Fut>(
        sig: &Arc<DbSignatory>,
        interval: Duration,
        ttl: Option<Duration>,
        wait: F,
    ) where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = sig
            .spawn_auto_rotation_with_final_expiry(Some(interval), ttl, async move {
                let _ = shutdown_rx.await;
            })
            .expect("valid rotation config")
            .expect("auto-rotation spawned");

        wait().await;

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("loop stops")
            .expect("no panic");
    }

    #[tokio::test]
    async fn rotate_aged_keysets_sets_rolling_final_expiry_from_ttl() {
        let sig = test_signatory(b"test-seed-rolling-ttl").await;
        let fixed_expiry = unix_time() + 1_000;
        let ttl = Duration::from_secs(10_000);
        let aged = unix_time() - 120;

        seed_v2(&sig, CurrencyUnit::Sat, None, aged).await;
        seed_v2(&sig, CurrencyUnit::Usd, Some(fixed_expiry), aged).await;

        let before = unix_time();
        sig.rotate_aged_keysets(Duration::from_secs(60), Some(ttl))
            .await;
        let after = unix_time();

        for unit in [CurrencyUnit::Sat, CurrencyUnit::Usd] {
            let rotated = active_keyset(&sig, &unit).await;
            let expiry = rotated.final_expiry.expect("rolling final_expiry");
            assert_ne!(expiry, fixed_expiry);
            assert!((before + ttl.as_secs()..=after + ttl.as_secs()).contains(&expiry));
            assert_eq!(
                rotated.id.get_version(),
                cdk_common::nut02::KeySetVersion::Version01
            );
        }
    }

    #[tokio::test]
    async fn rotate_aged_keysets_noop_without_active_keysets() {
        let sig = test_signatory(b"test-seed-noop").await;

        let before = sig.keysets().await.expect("keysets").keysets.len();
        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;
        let after = sig.keysets().await.expect("keysets").keysets.len();

        assert_eq!(before, 0, "fresh signatory has no keysets");
        assert_eq!(after, before, "no active keysets means nothing to rotate");
    }

    #[tokio::test]
    async fn rotate_aged_keysets_ignores_inactive_keysets() {
        let sig = test_signatory(b"test-seed-inactive").await;

        seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        let total = |ks: &SignatoryKeysets| ks.keysets.len();
        let active_sat = |ks: &SignatoryKeysets| {
            ks.keysets
                .iter()
                .filter(|k| k.active && k.unit == CurrencyUnit::Sat)
                .count()
        };

        let after_seed = sig.keysets().await.expect("keysets");
        assert_eq!(total(&after_seed), 1);
        assert_eq!(active_sat(&after_seed), 1);

        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;
        let after_first = sig.keysets().await.expect("keysets");
        assert_eq!(
            total(&after_first),
            2,
            "one rotation adds exactly one keyset"
        );
        assert_eq!(active_sat(&after_first), 1, "exactly one active Sat keyset");

        // The first rotation left an active keyset of age zero. Give it an age,
        // so the next pass finds it due. The keyset that the first pass retired
        // stays inactive and old. A second rotation of an inactive keyset
        // therefore grows the count by more than one.
        age_active_keyset(&sig, &CurrencyUnit::Sat, 120).await;

        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;
        let after_second = sig.keysets().await.expect("keysets");
        assert_eq!(
            total(&after_second),
            3,
            "second rotation adds exactly one more; inactive keysets are not re-rotated"
        );
        assert_eq!(
            active_sat(&after_second),
            1,
            "still exactly one active Sat keyset"
        );
    }

    #[tokio::test]
    async fn rotate_aged_keysets_rotates_all_aged_units() {
        let sig = test_signatory(b"test-seed-multi-unit").await;

        let sat = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;
        let usd = seed_aged_keyset(
            &sig,
            CurrencyUnit::Usd,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        let new_sat = active_keyset(&sig, &CurrencyUnit::Sat).await;
        let new_usd = active_keyset(&sig, &CurrencyUnit::Usd).await;
        assert_ne!(new_sat.id, sat, "Sat keyset should rotate");
        assert_ne!(new_usd.id, usd, "Usd keyset should rotate");
    }

    /// The loop polls at least every `MAX_TICK_INTERVAL`, so almost every tick
    /// has no due keyset. Such a tick must open no transaction. An open takes
    /// the global keyset lock that every process shares, and it holds the
    /// rotation lock that a real rotation needs.
    #[tokio::test]
    async fn sweep_with_nothing_due_touches_the_database_not_at_all() {
        let (store, _fail_unit, transactions) = FailUnitDb::new().await;
        let sig = Arc::new(
            DbSignatory::new(
                store,
                b"test-seed-quiet-tick",
                Default::default(),
                Default::default(),
            )
            .await
            .expect("DbSignatory::new"),
        );

        seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        transactions.store(0, Ordering::SeqCst);
        sig.rotate_aged_keysets(Duration::from_secs(600), None)
            .await;

        assert_eq!(
            transactions.load(Ordering::SeqCst),
            0,
            "a sweep with nothing due must not open a transaction"
        );
    }

    /// Each unit rotates on its own through its own transaction. A unit with a
    /// failed write therefore stays as it is, and the sweep continues with the
    /// other units.
    #[tokio::test]
    async fn a_failing_unit_does_not_stop_the_sweep() {
        let (store, fail_unit, _transactions) = FailUnitDb::new().await;
        let sig = Arc::new(
            DbSignatory::new(
                store,
                b"test-seed-one-unit-fails",
                Default::default(),
                Default::default(),
            )
            .await
            .expect("DbSignatory::new"),
        );

        let sat = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;
        let usd = seed_aged_keyset(
            &sig,
            CurrencyUnit::Usd,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        *fail_unit.lock().expect("lock") = Some(CurrencyUnit::Usd);
        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        assert_ne!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Sat),
            Some(sat),
            "a unit that can rotate is not held back by one that cannot"
        );
        assert_eq!(
            db_active_keyset_id(&sig, &CurrencyUnit::Usd).await,
            Some(usd),
            "the failing unit is rolled back to the keyset it had"
        );

        *fail_unit.lock().expect("lock") = None;
        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        assert_ne!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Usd),
            Some(usd),
            "the unit rotates once its write stops failing"
        );
    }

    /// A keyset that can never rotate must not take the global keyset lock on
    /// every tick. Every instance in the fleet shares that lock, so every
    /// instance pays for one broken unit.
    #[tokio::test]
    async fn an_amountless_keyset_is_skipped_without_touching_the_database() {
        let (store, _fail_unit, transactions) = FailUnitDb::new().await;
        let sig = Arc::new(
            DbSignatory::new(
                store,
                b"test-seed-empty-amounts",
                Default::default(),
                Default::default(),
            )
            .await
            .expect("DbSignatory::new"),
        );

        let seeded = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        transactions.store(0, Ordering::SeqCst);
        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        assert_eq!(
            transactions.load(Ordering::SeqCst),
            0,
            "an amountless keyset is the only due one, so no transaction is opened"
        );
        assert_eq!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Sat),
            Some(seeded),
            "the amountless keyset stays active rather than rotating"
        );
    }

    /// A custom derivation path is fixed, so a rotation of the unit derives the
    /// keyset that the unit has. The write puts the same id over itself, with a
    /// new `valid_from` and a higher keyset epoch, and every peer then reloads.
    /// The sweep leaves the unit alone instead, and an explicit rotation stays
    /// available.
    #[tokio::test]
    async fn a_unit_pinned_to_a_custom_path_is_not_auto_rotated() {
        let (store, _fail_unit, transactions) = FailUnitDb::new().await;
        let custom_paths = HashMap::from([(
            CurrencyUnit::Sat,
            "m/0'/0'/0'"
                .parse::<DerivationPath>()
                .expect("derivation path"),
        )]);
        let sig = Arc::new(
            DbSignatory::new(
                store,
                b"test-seed-pinned-path",
                Default::default(),
                custom_paths,
            )
            .await
            .expect("DbSignatory::new"),
        );

        let seeded = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        transactions.store(0, Ordering::SeqCst);
        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        assert_eq!(
            transactions.load(Ordering::SeqCst),
            0,
            "a pinned unit is skipped before the keyset lock is taken"
        );
        assert_eq!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Sat),
            Some(seeded),
            "the pinned unit keeps the keyset it has"
        );
    }

    /// The replacement inherits the expiry of the retired keyset, so the
    /// replacement of an expired keyset is expired at birth. A rotation then
    /// writes an unusable keyset on every tick and logs a success.
    #[tokio::test]
    async fn auto_rotation_skips_an_expired_active_keyset() {
        let (store, _fail_unit, transactions) = FailUnitDb::new().await;
        let sig = Arc::new(
            DbSignatory::new(
                store.clone(),
                b"test-seed-expired-active-keyset",
                Default::default(),
                Default::default(),
            )
            .await
            .expect("DbSignatory::new"),
        );

        let seeded = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version01,
            Some(unix_time() - 1),
            120,
        )
        .await;

        let epoch_before = store.keysets_epoch().await.expect("epoch");
        transactions.store(0, Ordering::SeqCst);

        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;
        sig.rotate_aged_keysets(Duration::from_secs(60), Some(Duration::from_secs(3600)))
            .await;

        assert_eq!(
            transactions.load(Ordering::SeqCst),
            0,
            "the expired keyset is the only due one, so no transaction is opened"
        );
        assert_eq!(
            store.keysets_epoch().await.expect("epoch"),
            epoch_before,
            "nothing was written"
        );
        assert_eq!(
            db_keyset_ids(&sig).await.len(),
            1,
            "no replacement keyset was created"
        );
        assert_eq!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Sat),
            Some(seeded),
            "the expired keyset stays active until it is rotated explicitly"
        );
    }

    /// The sweep excludes an expired keyset until an operator rotates it, so
    /// the warning is a reminder and deserves a repeat. The cadence of the
    /// rotation loop is much too fast for a reminder.
    #[tokio::test]
    async fn a_skipped_keyset_warns_on_a_slow_cadence() {
        let sig = test_signatory(b"test-seed-expired-warn-cadence").await;
        let id = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version01,
            Some(unix_time() - 1),
            120,
        )
        .await;

        let now = unix_time();

        assert!(sig.should_report(id, now), "the first skip is reported");
        assert!(
            !sig.should_report(id, now + MAX_TICK_INTERVAL.as_secs()),
            "a tick later nothing has changed, so it is not reported again"
        );
        assert!(
            sig.should_report(id, now + WARN_INTERVAL.as_secs()),
            "the reminder fires once the repeat interval has passed"
        );

        sig.due_keysets(now + WARN_INTERVAL.as_secs(), 60, None);
        assert!(
            sig.warned_at.lock().contains_key(&id),
            "a keyset that is still active keeps its report state"
        );
    }

    #[tokio::test]
    async fn spawn_auto_rotation_stops_when_signatory_dropped() {
        let sig = test_signatory(b"test-seed-drop").await;
        // A shutdown that never resolves, so the loop exits only through the
        // drop of the signatory.
        let handle = sig
            .spawn_auto_rotation(Some(Duration::from_secs(1)), std::future::pending())
            .expect("an interval of one second spawns the task");

        // Drop the one strong reference. The weak upgrade in the task then
        // fails, and the loop exits on its next tick.
        drop(sig);

        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("auto rotation task should stop after the signatory is dropped")
            .expect("task should not panic");
    }

    #[tokio::test]
    async fn spawn_auto_rotation_stops_on_shutdown_signal() {
        // The signatory stays alive, so only the shutdown signal ends the loop.
        let sig = test_signatory(b"test-seed-shutdown").await;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = sig
            .spawn_auto_rotation(Some(Duration::from_secs(1)), async move {
                shutdown_rx.await.expect("shutdown sender alive")
            })
            .expect("an interval of one second spawns the task");

        shutdown_tx.send(()).expect("receiver alive");

        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("auto rotation task should stop after shutdown is signalled")
            .expect("task should not panic");
    }

    /// A sub-second interval truncates to a zero maximum age in
    /// `rotate_aged_keysets`, so every active keyset would rotate on every
    /// tick. The spawn treats such an interval as off.
    #[tokio::test]
    async fn spawn_auto_rotation_rejects_a_sub_second_interval() {
        let sig = test_signatory(b"test-seed-sub-second").await;
        let seeded = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            0,
        )
        .await;

        assert!(
            sig.spawn_auto_rotation(Some(Duration::from_millis(500)), std::future::pending())
                .is_none(),
            "an interval below one second must spawn no task"
        );
        assert_eq!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Sat),
            Some(seeded),
            "an active keyset must stay in place when rotation is off"
        );
    }

    #[tokio::test]
    async fn spawn_auto_rotation_validates_ttl_against_interval() {
        let sig = test_signatory(b"test-seed-invalid-ttl").await;

        let invalid_cases = [
            (Some(Duration::from_secs(60)), Some(Duration::from_secs(60))),
            (Some(Duration::from_secs(60)), Some(Duration::from_secs(30))),
            (
                Some(Duration::from_secs(60)),
                Some(Duration::from_millis(60_500)),
            ),
            (
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(u64::MAX)),
            ),
            (None, Some(Duration::from_secs(u64::MAX))),
        ];
        for (interval, ttl) in invalid_cases {
            assert!(
                sig.spawn_auto_rotation_with_final_expiry(interval, ttl, std::future::pending())
                    .is_err(),
                "expected error for interval={interval:?}, ttl={ttl:?}"
            );
        }

        // Sub-second TTL is treated as disabled (not rejected as <= interval).
        run_loop_until(
            &sig,
            Duration::from_secs(60),
            Some(Duration::from_millis(500)),
            || async {},
        )
        .await;
    }

    #[tokio::test]
    async fn next_rotation_sleep_and_loop_rotate_tight_ttl_before_expiry() {
        let interval = Duration::from_secs(180);
        let ttl = Duration::from_secs(181);

        // Aged 120s with 181s TTL: sleep wakes at 60s instead of 120s past expiry.
        // Backoff gates failed IDs without delaying other due units.
        let sig = test_signatory(b"test-seed-tight-ttl-poll").await;
        let now = unix_time();
        let now_instant = Instant::now();
        let sat_vf = now.saturating_sub(120);
        let sat_id = seed_v2(
            &sig,
            CurrencyUnit::Sat,
            Some(sat_vf + ttl.as_secs()),
            sat_vf,
        )
        .await;
        assert_eq!(
            sig.next_rotation_sleep(now, now_instant, interval, Some(ttl), &HashMap::new()),
            Duration::from_secs(60)
        );
        let usd_vf = now.saturating_sub(179);
        let usd_id = seed_v2(
            &sig,
            CurrencyUnit::Usd,
            Some(usd_vf + ttl.as_secs()),
            usd_vf,
        )
        .await;
        let backoff_sat = HashMap::from([(sat_id, now_instant + Duration::from_secs(120))]);
        assert_eq!(
            sig.next_rotation_sleep(now, now_instant, interval, Some(ttl), &backoff_sat),
            Duration::from_secs(1)
        );
        let backoff_both = HashMap::from([
            (sat_id, now_instant + Duration::from_secs(120)),
            (usd_id, now_instant + Duration::from_secs(120)),
        ]);
        assert_eq!(
            sig.next_rotation_sleep(now + 1, now_instant, interval, Some(ttl), &backoff_both),
            interval.min(MAX_TICK_INTERVAL)
        );

        // Both an approaching keyset (due in 1s) and an already-due keyset on
        // restart (due now) must rotate before their tight 181s TTL expires.
        for (seed, age) in [
            (b"test-seed-tight-ttl-approaching".as_slice(), 179u64),
            (b"test-seed-overdue-on-restart".as_slice(), 180u64),
        ] {
            let sig = test_signatory(seed).await;
            let vf = unix_time().saturating_sub(age);
            let seeded = seed_v2(&sig, CurrencyUnit::Sat, Some(vf + ttl.as_secs()), vf).await;
            let mut updates = sig.subscribe_keysets().await.expect("subscribe");
            let _ = updates.borrow_and_update();

            run_loop_until(&sig, interval, Some(ttl), || async move {
                tokio::time::timeout(Duration::from_secs(5), updates.changed())
                    .await
                    .expect("loop wakes before expiry")
                    .expect("keyset update");
            })
            .await;

            let rotated = active_keyset(&sig, &CurrencyUnit::Sat).await;
            assert_ne!(rotated.id, seeded);
            assert!(!rotated.is_expired());
        }
    }

    #[tokio::test]
    async fn rotate_keyset_with_ttl_skips_expired_active_keyset() {
        let sig = test_signatory(b"test-seed-ttl-skip-expired").await;
        let seeded = seed_v2(
            &sig,
            CurrencyUnit::Sat,
            Some(unix_time().saturating_sub(1)),
            unix_time().saturating_sub(10),
        )
        .await;

        let result = sig
            .rotate_keyset_with_ttl(
                RotateKeyArguments {
                    unit: CurrencyUnit::Sat,
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: 100,
                    keyset_id_type: cdk_common::nut02::KeySetVersion::Version01,
                    final_expiry: None,
                },
                Duration::from_secs(3600),
            )
            .await
            .expect("ok");

        assert!(result.is_none());
        assert_eq!(
            db_active_keyset_id(&sig, &CurrencyUnit::Sat).await,
            Some(seeded)
        );
    }

    /// A second rotation after the rotation of a peer is redundant and must not
    /// happen. The age check in `rotate_keyset_inner` runs after the reload of
    /// memory through the rotation transaction. The check therefore reads the
    /// new `valid_from` of the peer, and the unit is not due. The code compares
    /// no identity.
    #[tokio::test]
    async fn rotate_aged_keysets_skips_unit_a_peer_already_rotated() {
        let sig = test_signatory(b"test-seed-peer-rotation-skip").await;

        // The keyset that the stale snapshot of this signatory reads as due.
        let _seeded = seed_aged_keyset(
            &sig,
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            cdk_common::nut02::KeySetVersion::Version00,
            None,
            120,
        )
        .await;

        // A peer rotates the unit. Move the active pointer in the database and
        // leave the snapshot of this signatory alone. A second instance on the
        // same database leaves exactly this state.
        let external_path =
            derivation_path_from_unit(CurrencyUnit::Sat, 99).expect("derivation path");
        let (external_keyset, mut external_info) = create_new_keyset(
            &SECP256K1,
            sig.xpriv,
            external_path,
            Some(99),
            CurrencyUnit::Sat,
            &[1, 2, 4, 8],
            0,
            None,
            cdk_common::nut02::KeySetVersion::Version00,
        );
        // This new `valid_from` is the whole mechanism for the skip.
        external_info.valid_from = unix_time();
        let external_id = external_keyset.id;
        let mut tx = sig.localstore.begin_transaction().await.expect("begin tx");
        tx.add_keyset_info(external_info).await.expect("add keyset");
        tx.set_active_keyset(CurrencyUnit::Sat, external_id)
            .await
            .expect("set active");
        tx.commit().await.expect("commit");

        let epoch_before = sig.localstore.keysets_epoch().await.expect("epoch");
        sig.rotate_aged_keysets(Duration::from_secs(60), None).await;

        assert_eq!(
            sig.localstore.keysets_epoch().await.expect("epoch"),
            epoch_before,
            "a unit the peer already rotated must not be rotated again"
        );
        assert_eq!(
            db_keyset_ids(&sig).await.len(),
            2,
            "no third keyset was created"
        );
        assert_eq!(
            db_active_keyset_id(&sig, &CurrencyUnit::Sat).await,
            Some(external_id),
            "the peer's active pointer stands",
        );
        // This assertion holds only when the sweep opens its transaction and
        // takes the view of the peer. A decision from the stale snapshot alone
        // gives another result.
        assert_eq!(
            memory_active_keyset_id(&sig, &CurrencyUnit::Sat),
            Some(external_id),
            "the sweep's under-lock reload adopts the peer's keyset"
        );
    }
}
