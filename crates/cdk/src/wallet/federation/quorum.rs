//! Generic member fanout, retry, and threshold-quorum response collection.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::error::ErrorResponse;
use cdk_common::federation::MemberId;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;

use super::connector::FederatedMintConnector;
use crate::wallet::MintConnector;
use crate::Error;

pub(super) const FEDERATION_CATCH_UP_MAX_RETRIES: u16 = 100;
const FEDERATION_CATCH_UP_RETRY_DELAY: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub(super) struct FederationMemberFailure {
    pub(super) member_id: MemberId,
    pub(super) error: Error,
    pub(super) rejection: Option<ErrorResponse>,
}

pub(super) fn into_wallet_error(error: Error) -> Error {
    match error {
        Error::MintErrorResponse(response) => Error::from(response),
        error => error,
    }
}

// A quorum can conclusively reject this request even when the error is not
// safe for wallet proof rollback (for example, the inputs are already spent).
fn is_terminal_member_rejection(error: &Error) -> bool {
    error.is_definitive_failure()
        || matches!(
            error,
            Error::TokenAlreadySpent | Error::BlindedMessageAlreadySigned
        )
}

impl FederationMemberFailure {
    pub(super) fn new(member_id: MemberId, error: Error) -> Self {
        if let Error::MintErrorResponse(rejection) = error {
            let error = Error::from(rejection.clone());
            let rejection = is_terminal_member_rejection(&error).then_some(rejection);
            return Self {
                member_id,
                error,
                rejection,
            };
        }

        if is_terminal_member_rejection(&error) {
            let rejection = ErrorResponse::from(error);
            return Self {
                member_id,
                error: Error::from(rejection.clone()),
                rejection: Some(rejection),
            };
        }

        Self {
            member_id,
            error,
            rejection: None,
        }
    }
}

#[derive(Debug)]
pub(super) struct FederationMemberResults<R> {
    pub(super) responses: Vec<(MemberId, R)>,
    pub(super) failures: Vec<FederationMemberFailure>,
}

impl<R> FederationMemberResults<R> {
    pub(super) fn failure_summary(&self) -> String {
        self.failures
            .iter()
            .map(|failure| format!("member {}: {}", failure.member_id, failure.error))
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub(super) fn threshold_rejection(&self, threshold: usize) -> Option<ErrorResponse> {
        threshold_rejection(&self.failures, threshold).cloned()
    }

    pub(super) fn catch_up_error(&self) -> Option<Error> {
        (!self.failures.is_empty()
            && self
                .failures
                .iter()
                .all(|failure| failure.error.is_federation_catch_up()))
        .then(|| Error::FederationCatchUp {
            detail: format!(
                "federation members did not finish catching up before the wallet retry deadline: {}",
                self.failure_summary()
            ),
        })
    }
}

pub(super) fn threshold_rejection(
    failures: &[FederationMemberFailure],
    threshold: usize,
) -> Option<&ErrorResponse> {
    failures.iter().find_map(|candidate| {
        let rejection = candidate.rejection.as_ref()?;
        (failures
            .iter()
            .filter(|failure| failure.rejection.as_ref() == Some(rejection))
            .count()
            >= threshold)
            .then_some(rejection)
    })
}

/// Groups `items` by the view `view_of` computes, keeping first-seen order.
///
/// Member responses are grouped by the part that must agree for a quorum.
/// Responses whose `view_of` returns an error are logged and skipped so up to
/// `n - threshold` malformed member responses cannot poison an honest quorum.
pub(super) fn group_by_view<T, V, I, F>(items: I, mut view_of: F) -> Vec<(V, Vec<T>)>
where
    I: IntoIterator<Item = T>,
    V: PartialEq,
    F: FnMut(&T) -> Result<V, Error>,
{
    let mut groups: Vec<(V, Vec<T>)> = Vec::new();
    for item in items {
        let view = match view_of(&item) {
            Ok(view) => view,
            Err(err) => {
                tracing::warn!("ignoring invalid federation member response: {}", err);
                continue;
            }
        };
        match groups.iter().position(|(candidate, _)| *candidate == view) {
            Some(index) => groups[index].1.push(item),
            None => groups.push((view, vec![item])),
        }
    }
    groups
}

/// The first group, in first-seen order, with at least `threshold` members.
pub(super) fn first_quorum<V, T>(
    groups: Vec<(V, Vec<T>)>,
    threshold: usize,
) -> Option<(V, Vec<T>)> {
    groups
        .into_iter()
        .find(|(_, members)| members.len() >= threshold)
}

/// Collection policy for [`FederatedMintConnector::collect_threshold_response`].
#[derive(Debug, Clone, Copy)]
pub(super) struct ThresholdCollectSpec {
    pub(super) timeout_operation: &'static str,
    pub(super) insufficient_label: &'static str,
    pub(super) timeout: Duration,
    pub(super) stop_on_rejection: bool,
    pub(super) propagate_catch_up: bool,
    pub(super) propagate_aggregation_error: bool,
    pub(super) include_aggregation_in_insufficient: bool,
}

impl FederatedMintConnector {
    pub(super) fn effective_fanout_concurrency(&self) -> usize {
        self.config
            .fanout_concurrency
            .min(self.member_connectors.len())
            .max(1)
    }

    pub(super) async fn call_first_healthy_member<R, F, Fut>(
        &self,
        operation: &str,
        mut call_member: F,
    ) -> Result<R, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<R, Error>>,
    {
        let mut failures = Vec::new();

        for (member_id, connector) in &self.member_connectors {
            match tokio::time::timeout(
                self.config.member_fallback_timeout,
                call_member(connector.clone()),
            )
            .await
            {
                Err(_) => failures.push(format!(
                    "member {}: timed out after {}s",
                    member_id,
                    self.config.member_fallback_timeout.as_secs()
                )),
                Ok(result) => match result {
                    Ok(response) => return Ok(response),
                    Err(err) if err.is_definitive_failure() => {
                        return Err(into_wallet_error(err));
                    }
                    Err(err) => failures.push(format!("member {}: {}", member_id, err)),
                },
            }
        }

        Err(Error::InvalidMintResponse(format!(
            "no healthy federation member accepted {}: {}",
            operation,
            failures.join("; ")
        )))
    }

    pub(super) async fn collect_member_results<R, F, Fut, Stop>(
        &self,
        mut call_member: F,
        per_member_timeout: Option<Duration>,
        max_member_retries: u16,
        timeout_operation: &'static str,
        mut stop_after: Stop,
    ) -> FederationMemberResults<R>
    where
        F: FnMut(MemberId, Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<R, Error>>,
        Stop: FnMut(&[(MemberId, R)], &[FederationMemberFailure]) -> bool,
    {
        let mut responses = Vec::new();
        let mut failures = Vec::new();
        let mut members = self.member_connectors.iter();
        let mut pending = FuturesUnordered::new();
        let concurrency = self.effective_fanout_concurrency();
        let start_call = |member_id: MemberId,
                          attempt: u16,
                          retry_delay: Option<Duration>,
                          fut: Fut| async move {
            if let Some(retry_delay) = retry_delay {
                tokio::time::sleep(retry_delay).await;
            }
            let result = match per_member_timeout {
                Some(timeout) => match tokio::time::timeout(timeout, fut).await {
                    Ok(result) => result,
                    Err(_) => Err(Error::InvalidMintResponse(format!(
                        "member {} {} timed out after {}s",
                        member_id,
                        timeout_operation,
                        timeout.as_secs()
                    ))),
                },
                None => fut.await,
            };
            (member_id, attempt, result)
        };

        while pending.len() < concurrency {
            let Some((member_id, connector)) = members.next() else {
                break;
            };
            pending.push(start_call(
                *member_id,
                0,
                None,
                call_member(*member_id, connector.clone()),
            ));
        }

        while let Some((member_id, attempt, result)) = pending.next().await {
            match result {
                Ok(response) => responses.push((member_id, response)),
                Err(err) => {
                    let catch_up_retry = err.is_federation_catch_up();
                    let retry_limit = if catch_up_retry {
                        max_member_retries.max(FEDERATION_CATCH_UP_MAX_RETRIES)
                    } else {
                        max_member_retries
                    };
                    if !err.is_definitive_failure() && attempt < retry_limit {
                        if let Some(connector) = self.member_connectors.get(&member_id).cloned() {
                            pending.push(start_call(
                                member_id,
                                attempt.saturating_add(1),
                                catch_up_retry.then_some(FEDERATION_CATCH_UP_RETRY_DELAY),
                                call_member(member_id, connector),
                            ));
                            continue;
                        }
                    }

                    failures.push(FederationMemberFailure::new(member_id, err));
                }
            }

            while pending.len() < concurrency {
                let Some((member_id, connector)) = members.next() else {
                    break;
                };
                pending.push(start_call(
                    *member_id,
                    0,
                    None,
                    call_member(*member_id, connector.clone()),
                ));
            }

            if members.len() == 0 && stop_after(&responses, &failures) {
                // Poll every already-scheduled member once before returning. This starts
                // the full default fanout without making threshold liveness wait for a
                // slow minority.
                while let Some((member_id, _, result)) = pending.next().now_or_never().flatten() {
                    match result {
                        Ok(response) => responses.push((member_id, response)),
                        Err(err) => failures.push(FederationMemberFailure::new(member_id, err)),
                    }
                }
                return FederationMemberResults {
                    responses,
                    failures,
                };
            }
        }

        FederationMemberResults {
            responses,
            failures,
        }
    }

    /// Fan out a member call and stop as soon as `aggregate_responses` reaches a valid threshold
    /// quorum (or a threshold rejection is observed when enabled), returning the cached aggregate
    /// directly without re-running aggregation.
    pub(super) async fn collect_threshold_response<R, T, F, Fut, Agg>(
        &self,
        spec: ThresholdCollectSpec,
        mut call_member: F,
        mut aggregate_responses: Agg,
    ) -> Result<T, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<R, Error>>,
        Agg: FnMut(&[(MemberId, R)]) -> Result<T, Error>,
    {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let mut aggregate: Option<Result<T, Error>> = None;
        let results = self
            .collect_member_results(
                |_member_id, connector| call_member(connector),
                Some(spec.timeout),
                self.config.member_request_max_retries,
                spec.timeout_operation,
                |responses, failures| {
                    if responses.len() >= threshold {
                        aggregate = Some(aggregate_responses(responses));
                    }
                    aggregate.as_ref().is_some_and(Result::is_ok)
                        || (spec.stop_on_rejection
                            && threshold_rejection(failures, threshold).is_some())
                },
            )
            .await;

        // Ready responses drained after an early stop (such as a rejection) may still
        // complete an honest quorum. Only retry when we do not already have an `Ok` result.
        if !aggregate.as_ref().is_some_and(Result::is_ok) && results.responses.len() >= threshold {
            aggregate = Some(aggregate_responses(&results.responses));
        }

        match aggregate {
            Some(Ok(response)) => Ok(response),
            Some(Err(err)) if spec.propagate_aggregation_error => Err(err),
            other => {
                if spec.stop_on_rejection {
                    if let Some(rejection) = results.threshold_rejection(threshold) {
                        return Err(Error::from(rejection));
                    }
                }
                if spec.propagate_catch_up {
                    if let Some(catch_up_error) = results.catch_up_error() {
                        return Err(catch_up_error);
                    }
                }
                if spec.include_aggregation_in_insufficient {
                    let aggregation = match other {
                        Some(Err(err)) => err.to_string(),
                        _ => "no matching threshold".to_string(),
                    };
                    return Err(Error::InvalidMintResponse(format!(
                        "insufficient federation {}: required {}, received {}, failures: {}, aggregation: {}",
                        spec.insufficient_label,
                        threshold,
                        results.responses.len(),
                        results.failure_summary(),
                        aggregation
                    )));
                }
                Err(Error::InvalidMintResponse(format!(
                    "insufficient federation {}: required {}, received {}, failures: {}",
                    spec.insufficient_label,
                    threshold,
                    results.responses.len(),
                    results.failure_summary()
                )))
            }
        }
    }
}
