//! Per-member DKG rate-limiting, admission state, and bounded CPU execution.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cdk::federation::{FederationConfig, FederationDkgFinalizedMemberConfig, MemberId};

use crate::FederationDkgMemberAdmissionHandle;

// The blocking closure owns the permit so cancellation cannot admit
// overlapping uncancellable DKG work.
pub static FEDERATION_DKG_CPU_ADMISSION: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(1);

#[derive(Debug)]
pub struct FederationDkgAdmissionState {
    pub members: BTreeMap<MemberId, Arc<FederationDkgMemberAdmission>>,
    pub finalized_config: tokio::sync::OnceCell<Arc<FederationDkgFinalizedMemberConfig>>,
}

impl FederationDkgAdmissionState {
    pub fn get(&self, member: &MemberId) -> Option<&Arc<FederationDkgMemberAdmission>> {
        self.members.get(member)
    }
}

#[derive(Debug)]
pub struct FederationDkgMemberAdmission {
    pub in_flight: Arc<tokio::sync::Semaphore>,
    pub rate_limit: Mutex<FederationDkgMemberRateLimit>,
}

#[derive(Debug)]
pub struct FederationDkgMemberRateLimit {
    pub capacity: usize,
    pub available: usize,
    pub refill_interval: Duration,
    pub last_refill: Instant,
}

impl FederationDkgMemberRateLimit {
    pub fn new(capacity: usize, refill_interval: Duration) -> Self {
        Self {
            capacity,
            available: capacity,
            refill_interval,
            last_refill: Instant::now(),
        }
    }

    pub fn try_acquire_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        let refill_count = elapsed.as_nanos() / self.refill_interval.as_nanos();
        if refill_count >= self.capacity as u128 {
            self.available = self.capacity;
            self.last_refill = now;
        } else if refill_count > 0 {
            let refill_count =
                usize::try_from(refill_count).expect("bounded DKG request refill count fits usize");
            self.available = self.capacity.min(self.available + refill_count);
            self.last_refill += self.refill_interval
                * u32::try_from(refill_count).expect("bounded DKG request refill count fits u32");
        }

        match self.available.checked_sub(1) {
            Some(remaining) => {
                self.available = remaining;
                true
            }
            None => false,
        }
    }
}

pub fn federation_dkg_member_admission(
    public_config: &FederationConfig,
    member_request_burst: usize,
    member_request_refill_interval: Duration,
) -> FederationDkgMemberAdmissionHandle {
    Arc::new(FederationDkgAdmissionState {
        members: public_config
            .members
            .keys()
            .copied()
            .map(|member_id| {
                (
                    member_id,
                    Arc::new(FederationDkgMemberAdmission {
                        in_flight: Arc::new(tokio::sync::Semaphore::new(1)),
                        rate_limit: Mutex::new(FederationDkgMemberRateLimit::new(
                            member_request_burst,
                            member_request_refill_interval,
                        )),
                    }),
                )
            })
            .collect(),
        finalized_config: tokio::sync::OnceCell::new(),
    })
}

pub async fn run_federation_dkg_cpu_task<T, E, F>(
    join_error: &'static str,
    task: F,
) -> Result<T, cdk::Error>
where
    T: Send + 'static,
    E: Into<cdk::Error> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    run_federation_dkg_cpu_task_with_admission(&FEDERATION_DKG_CPU_ADMISSION, join_error, task)
        .await
}

pub async fn run_federation_dkg_cpu_task_with_admission<T, E, F>(
    admission: &'static tokio::sync::Semaphore,
    join_error: &'static str,
    task: F,
) -> Result<T, cdk::Error>
where
    T: Send + 'static,
    E: Into<cdk::Error> + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    let permit = admission
        .acquire()
        .await
        .map_err(|_| cdk::Error::Custom("federation DKG CPU admission closed".to_string()))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task()
    })
    .await
    .map_err(|_| cdk::Error::Custom(join_error.to_string()))?
    .map_err(Into::into)
}
