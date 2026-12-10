//! Operation response caching, waiter registration, and applied-frontier notifications.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
#[cfg(any(test, feature = "test-utils"))]
use std::time::Duration;

use cdk::federation::{FederationError, FederationOperationId, FederationSubmitOperationResponse};

#[derive(Debug)]
pub struct FederationOperationNotifications {
    pub inner: Mutex<FederationOperationNotificationState>,
    applied_frontier: tokio::sync::watch::Sender<u64>,
    #[cfg(any(test, feature = "test-utils"))]
    pub waiter_count_changed: tokio::sync::Notify,
}

impl Default for FederationOperationNotifications {
    fn default() -> Self {
        let (applied_frontier, _) = tokio::sync::watch::channel(0);
        Self {
            inner: Mutex::new(FederationOperationNotificationState::default()),
            applied_frontier,
            #[cfg(any(test, feature = "test-utils"))]
            waiter_count_changed: tokio::sync::Notify::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct FederationOperationNotificationState {
    pub outcomes: HashMap<FederationOperationId, FederationSubmitOperationResponse>,
    pub outcome_order: VecDeque<FederationOperationId>,
    pub notifiers: HashMap<FederationOperationId, FederationOperationNotifier>,
    pub waiter_count: usize,
    pub response_cache_lookups: u64,
    pub response_cache_hits: u64,
    pub duplicate_submissions: u64,
    pub duplicate_pending_waiter_joins: u64,
}

impl FederationOperationNotificationState {
    pub fn record_response_cache_lookup(&mut self, hit: bool) {
        self.response_cache_lookups = self.response_cache_lookups.saturating_add(1);
        if hit {
            self.response_cache_hits = self.response_cache_hits.saturating_add(1);
        }
    }

    pub fn record_duplicate_submission(&mut self) {
        self.duplicate_submissions = self.duplicate_submissions.saturating_add(1);
    }

    pub fn record_duplicate_pending_waiter_join(&mut self) {
        self.record_duplicate_submission();
        self.duplicate_pending_waiter_joins = self.duplicate_pending_waiter_joins.saturating_add(1);
    }

    pub fn prune_outcomes(&mut self, response_cache_limit: usize) {
        while self.outcomes.len() > response_cache_limit {
            let Some(operation_id) = self.outcome_order.pop_front() else {
                break;
            };
            self.outcomes.remove(&operation_id);
        }
    }
}

#[derive(Debug)]
pub struct FederationOperationNotifier {
    pub sender: tokio::sync::watch::Sender<Option<FederationSubmitOperationResponse>>,
    pub waiters: usize,
}

impl Default for FederationOperationNotifier {
    fn default() -> Self {
        let (sender, _) = tokio::sync::watch::channel(None);
        Self { sender, waiters: 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FederationOperationNotificationStats {
    pub pending_response_waiters: usize,
    pub response_cache_items: usize,
    pub response_cache_lookups: u64,
    pub response_cache_hits: u64,
    pub duplicate_submissions: u64,
    pub duplicate_pending_waiter_joins: u64,
}

#[allow(missing_debug_implementations)]
pub enum FederationOperationWaitRegistration<'a> {
    Outcome(Box<FederationSubmitOperationResponse>),
    Waiting(FederationOperationWaiter<'a>),
}

impl<'a> FederationOperationWaitRegistration<'a> {
    pub async fn wait(self) -> FederationSubmitOperationResponse {
        match self {
            Self::Outcome(response) => *response,
            Self::Waiting(waiter) => waiter.wait().await,
        }
    }
}

#[allow(missing_debug_implementations)]
pub struct FederationOperationWaiter<'a> {
    pub notifications: &'a FederationOperationNotifications,
    pub operation_id: FederationOperationId,
    pub receiver: tokio::sync::watch::Receiver<Option<FederationSubmitOperationResponse>>,
}

impl<'a> FederationOperationWaiter<'a> {
    pub async fn wait(mut self) -> FederationSubmitOperationResponse {
        if let Ok(guard) = self.receiver.wait_for(Option::is_some).await {
            if let Some(response) = guard.clone() {
                return response;
            }
        }
        self.notifications
            .waiter_response(self.operation_id)
            .expect("notified federation operation has an accepted outcome")
    }
}

impl Drop for FederationOperationWaiter<'_> {
    fn drop(&mut self) {
        self.notifications.release_waiter(self.operation_id);
    }
}

impl FederationOperationNotifications {
    pub fn lock_inner(&self) -> std::sync::MutexGuard<'_, FederationOperationNotificationState> {
        self.inner
            .lock()
            .expect("federation operation notification state mutex poisoned")
    }

    pub fn notify(&self, response: FederationSubmitOperationResponse, response_cache_limit: usize) {
        let operation_id = response.operation_id;
        let mut inner = self.lock_inner();
        if !inner.outcomes.contains_key(&operation_id) {
            inner.outcome_order.push_back(operation_id);
        }
        inner.outcomes.insert(operation_id, response.clone());
        if let Some(notifier) = inner.notifiers.get(&operation_id) {
            notifier.sender.send_replace(Some(response));
        }
        inner.prune_outcomes(response_cache_limit);
    }

    pub fn register_waiter(
        &self,
        operation_id: FederationOperationId,
        waiter_limit: usize,
    ) -> Result<FederationOperationWaitRegistration<'_>, cdk::Error> {
        let mut inner = self.lock_inner();
        if let Some(response) = inner.outcomes.get(&operation_id) {
            let response = response.clone();
            inner.record_response_cache_lookup(true);
            return Ok(FederationOperationWaitRegistration::Outcome(Box::new(
                response,
            )));
        }
        inner.record_response_cache_lookup(false);
        if let Some(response) = inner
            .notifiers
            .get(&operation_id)
            .and_then(|notifier| notifier.sender.borrow().clone())
        {
            return Ok(FederationOperationWaitRegistration::Outcome(Box::new(
                response,
            )));
        }
        if inner.waiter_count >= waiter_limit {
            return Err(cdk::Error::from(
                FederationError::ResponseWaiterLimitExceeded {
                    waiting: inner.waiter_count,
                    max: waiter_limit,
                },
            ));
        }
        let receiver = {
            let notifier = inner.notifiers.entry(operation_id).or_default();
            notifier.waiters = notifier.waiters.saturating_add(1);
            notifier.sender.subscribe()
        };
        inner.waiter_count = inner.waiter_count.saturating_add(1);
        #[cfg(any(test, feature = "test-utils"))]
        self.waiter_count_changed.notify_waiters();
        Ok(FederationOperationWaitRegistration::Waiting(
            FederationOperationWaiter {
                notifications: self,
                operation_id,
                receiver,
            },
        ))
    }

    pub fn release_waiter(&self, operation_id: FederationOperationId) {
        let mut inner = self.lock_inner();
        inner.waiter_count = inner.waiter_count.saturating_sub(1);
        let remove_notifier = match inner.notifiers.get_mut(&operation_id) {
            Some(notifier) => {
                notifier.waiters = notifier.waiters.saturating_sub(1);
                notifier.waiters == 0
            }
            None => false,
        };
        if remove_notifier {
            inner.notifiers.remove(&operation_id);
        }
        #[cfg(any(test, feature = "test-utils"))]
        self.waiter_count_changed.notify_waiters();
    }

    pub fn waiter_response(
        &self,
        operation_id: FederationOperationId,
    ) -> Option<FederationSubmitOperationResponse> {
        let inner = self.lock_inner();
        inner
            .notifiers
            .get(&operation_id)
            .and_then(|notifier| notifier.sender.borrow().clone())
            .or_else(|| inner.outcomes.get(&operation_id).cloned())
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn pending_waiter_count(&self) -> usize {
        self.lock_inner().waiter_count
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub async fn wait_for_pending_waiter_count(&self, expected: usize) {
        let wait = async {
            loop {
                let changed = self.waiter_count_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.pending_waiter_count() == expected {
                    return;
                }
                changed.await;
            }
        };
        tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "timed out waiting for {expected} federation response waiters; found {}",
                    self.pending_waiter_count()
                )
            });
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn response_cache_count(&self) -> usize {
        self.lock_inner().outcomes.len()
    }

    pub fn record_duplicate_submission(&self) {
        self.lock_inner().record_duplicate_submission();
    }

    pub fn record_duplicate_pending_waiter_join(&self) {
        self.lock_inner().record_duplicate_pending_waiter_join();
    }

    pub fn stats(&self) -> FederationOperationNotificationStats {
        let inner = self.lock_inner();
        FederationOperationNotificationStats {
            pending_response_waiters: inner.waiter_count,
            response_cache_items: inner.outcomes.len(),
            response_cache_lookups: inner.response_cache_lookups,
            response_cache_hits: inner.response_cache_hits,
            duplicate_submissions: inner.duplicate_submissions,
            duplicate_pending_waiter_joins: inner.duplicate_pending_waiter_joins,
        }
    }

    pub async fn wait_for(
        &self,
        operation_id: FederationOperationId,
        waiter_limit: usize,
    ) -> Result<FederationSubmitOperationResponse, cdk::Error> {
        Ok(self
            .register_waiter(operation_id, waiter_limit)?
            .wait()
            .await)
    }

    /// Subscribe to notifications emitted whenever local journal application advances.
    pub fn subscribe_applied_frontier(&self) -> tokio::sync::watch::Receiver<u64> {
        self.applied_frontier.subscribe()
    }

    /// Return the latest locally applied journal frontier published by this runtime.
    pub fn applied_frontier(&self) -> u64 {
        *self.applied_frontier.borrow()
    }

    /// Publish a locally applied journal frontier update.
    ///
    /// Keeps the stored frontier monotonic while ensuring waiters still wake when
    /// `mutated` is true (for example, after retrying a previously failed entry).
    pub fn notify_applied_frontier(&self, next_index: u64, mutated: bool) {
        self.applied_frontier.send_if_modified(|current| {
            let advanced = next_index > *current;
            if advanced {
                *current = next_index;
            }
            advanced || mutated
        });
    }
}
