//! Mint/melt quote creation fallback, threshold visibility checks, and status/change aggregation.

use std::future::Future;
use std::sync::Arc;

use cdk_common::federation::MemberId;
use cdk_common::{
    MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse,
};

use super::connector::FederatedMintConnector;
use super::quorum::{first_quorum, group_by_view, into_wallet_error, ThresholdCollectSpec};
use super::shares::{RequestShareVerification, ShareAmountValidation};
use crate::nuts::{
    BlindSignature, BlindedMessage, CurrencyUnit, Id, MeltQuoteState, MintResponse, PaymentMethod,
};
use crate::wallet::MintConnector;
use crate::{Amount, Error};

#[derive(Debug, Clone, PartialEq, Eq)]
struct MeltChangeSignatureView {
    amount: Amount,
    keyset_id: Id,
    has_dleq: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MeltQuoteStatusView {
    method: PaymentMethod,
    quote: String,
    amount: Amount,
    fee_reserve: Amount,
    state: MeltQuoteState,
    payment_proof: Option<String>,
    request: Option<String>,
    unit: Option<CurrencyUnit>,
    change: Option<Vec<MeltChangeSignatureView>>,
}

enum MeltChangeOutcome {
    /// No change signatures to aggregate (either `None` or empty `Some([])`).
    NoChange,
    /// Change signatures were verified and aggregated against the requested outputs.
    Aggregated(Vec<BlindSignature>),
    /// Change signatures exist, but the connector does not hold the blinded outputs needed to
    /// verify them (allowed on status recovery, forbidden on direct `post_melt`).
    OmittedUnverified,
}

impl FederatedMintConnector {
    fn ordered_quote_creation_connectors(
        &self,
    ) -> Vec<(MemberId, Arc<dyn MintConnector + Send + Sync>)> {
        let member_connectors = &self.member_connectors;
        let mut ordered_connectors = Vec::with_capacity(member_connectors.len());
        if let Some(connector) = member_connectors.get(&self.quote_coordinator_member_id) {
            ordered_connectors.push((self.quote_coordinator_member_id, connector.clone()));
        }
        for (member_id, connector) in member_connectors {
            if *member_id != self.quote_coordinator_member_id {
                ordered_connectors.push((*member_id, connector.clone()));
            }
        }
        ordered_connectors
    }

    async fn verify_quote_visible_to_threshold<T, F, Fut>(
        &self,
        quote_kind: &'static str,
        mut visibility_check: F,
    ) -> Result<T, Error>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Error>>,
    {
        let mut last_error = None;
        for attempt in 1..=self.config.quote_visibility_attempts {
            match visibility_check().await {
                Ok(verified) => return Ok(verified),
                Err(err) => {
                    last_error = Some(err);
                    if attempt < self.config.quote_visibility_attempts {
                        tokio::time::sleep(self.config.quote_visibility_retry_delay).await;
                    }
                }
            }
        }

        Err(Error::InvalidMintResponse(format!(
            "federation {} quote was not threshold-visible after {} attempts: {}",
            quote_kind,
            self.config.quote_visibility_attempts,
            last_error
                .map(|err| err.to_string())
                .unwrap_or_else(|| "no status response".to_string())
        )))
    }

    async fn create_quote_with_fallback<R, F, Fut, Validate, Verify, VerifyFut>(
        &self,
        kind: &'static str,
        mut call_member: F,
        validate: Validate,
        mut verify_visible: Verify,
    ) -> Result<R, Error>
    where
        F: FnMut(Arc<dyn MintConnector + Send + Sync>) -> Fut,
        Fut: Future<Output = Result<R, Error>>,
        Validate: Fn(&R) -> Result<(), Error>,
        Verify: FnMut(R) -> VerifyFut,
        VerifyFut: Future<Output = Result<R, Error>>,
    {
        let mut failures = Vec::new();
        for (member_id, connector) in self.ordered_quote_creation_connectors() {
            match tokio::time::timeout(
                self.config.member_fallback_timeout,
                call_member(connector.clone()),
            )
            .await
            {
                Ok(Ok(response)) => match validate(&response) {
                    Ok(()) => match verify_visible(response).await {
                        Ok(verified_response) => return Ok(verified_response),
                        Err(error) => failures.push(format!("member {member_id}: {error}")),
                    },
                    Err(error) => failures.push(format!("member {member_id}: {error}")),
                },
                Ok(Err(error)) if error.is_definitive_failure() => {
                    return Err(into_wallet_error(error))
                }
                Ok(Err(error)) => failures.push(format!("member {member_id}: {error}")),
                Err(_) => failures.push(format!(
                    "member {member_id}: timed out after {}s",
                    self.config.member_fallback_timeout.as_secs()
                )),
            }
        }
        Err(Error::InvalidMintResponse(format!(
            "no healthy federation member accepted {kind} quote creation: {}",
            failures.join("; ")
        )))
    }

    pub(super) async fn create_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.create_quote_with_fallback(
            "mint",
            |connector| {
                let request = request.clone();
                async move { connector.post_mint_quote(request).await }
            },
            |response| validate_mint_quote_response(&request, response),
            |response| {
                let request = request.clone();
                async move {
                    self.verify_quote_visible_to_threshold("mint", || {
                        self.mint_quote_visibility_check(&request, &response)
                    })
                    .await
                }
            },
        )
        .await
    }

    pub(super) async fn create_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.create_quote_with_fallback(
            "melt",
            |connector| {
                let request = request.clone();
                async move { connector.post_melt_quote(request).await }
            },
            |response| validate_melt_quote_response(&request, response),
            |response| {
                let request = request.clone();
                async move {
                    self.verify_quote_visible_to_threshold("melt", || {
                        self.melt_quote_visibility_check(&request, &response)
                    })
                    .await
                }
            },
        )
        .await
    }

    async fn mint_quote_visibility_check(
        &self,
        request: &MintQuoteRequest,
        response: &MintQuoteResponse<String>,
    ) -> Result<MintQuoteResponse<String>, Error> {
        let method = response.method();
        let quote_id = response.quote().to_string();
        let visible_response = self.fetch_mint_quote_status(method, &quote_id).await?;
        validate_mint_quote_response(request, &visible_response)?;
        if !mint_quote_creation_matches_visible(response, &visible_response) {
            return Err(Error::InvalidMintResponse(
                "federation quote visibility disagreed with coordinator response".to_string(),
            ));
        }

        Ok(visible_response)
    }

    async fn melt_quote_visibility_check(
        &self,
        request: &MeltQuoteRequest,
        response: &MeltQuoteCreateResponse<String>,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        let method = response.method();
        let quote_id = response.quote().ok_or_else(|| {
            Error::InvalidMintResponse(
                "federation melt quote creation response omitted its quote id".to_string(),
            )
        })?;
        let visible_response = self
            .fetch_melt_quote_status_inner(method, quote_id, false)
            .await?;
        let visible_create = melt_quote_create_response_from_status(visible_response);
        validate_melt_quote_response(request, &visible_create)?;
        if !melt_quote_creation_matches_visible(response, &visible_create) {
            return Err(Error::InvalidMintResponse(
                "federation melt quote visibility disagreed with coordinator response".to_string(),
            ));
        }

        Ok(visible_create)
    }

    pub(super) async fn fetch_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        self.collect_threshold_response(
            ThresholdCollectSpec {
                timeout_operation: "mint quote status",
                insufficient_label: "mint quote status responses",
                timeout: self.config.quote_status_member_timeout,
                stop_on_rejection: false,
                propagate_catch_up: false,
                propagate_aggregation_error: true,
                include_aggregation_in_insufficient: false,
            },
            |connector| {
                let method = method.clone();
                let quote_id = quote_id.to_string();
                async move { connector.get_mint_quote_status(method, &quote_id).await }
            },
            |responses| {
                select_threshold_mint_quote_status(responses, threshold).ok_or_else(|| {
                    Error::InvalidMintResponse(format!(
                        "insufficient matching federation mint quote status responses: required {}",
                        threshold
                    ))
                })
            },
        )
        .await
    }

    pub(super) async fn fetch_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        self.fetch_melt_quote_status_inner(method, quote_id, true)
            .await
    }

    async fn fetch_melt_quote_status_inner(
        &self,
        method: PaymentMethod,
        quote_id: &str,
        require_consensus_for_unpaid: bool,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let retained_outputs = self.melt_change_outputs.read().await.get(quote_id).cloned();
        let mut verifier = RequestShareVerification::new(self, ShareAmountValidation::Change);
        let (response, evict_change, omitted_unverified_change) = self
            .collect_threshold_response(
                ThresholdCollectSpec {
                    timeout_operation: "melt quote status",
                    insufficient_label: "melt quote status responses",
                    timeout: self.config.quote_status_member_timeout,
                    stop_on_rejection: false,
                    propagate_catch_up: false,
                    propagate_aggregation_error: true,
                    include_aggregation_in_insufficient: false,
                },
                |connector| {
                    let method = method.clone();
                    let quote_id = quote_id.to_string();
                    async move { connector.get_melt_quote_status(method, &quote_id).await }
                },
                |responses| {
                    self.aggregate_melt_quote_status_response_with_verifier(
                        retained_outputs.as_deref(),
                        responses,
                        &mut verifier,
                        require_consensus_for_unpaid,
                    )
                },
            )
            .await?;

        if omitted_unverified_change {
            tracing::warn!(
                quote_id,
                "omitting unverified federation melt status change; recover it from persisted outputs"
            );
        }
        if evict_change {
            self.melt_change_outputs.write().await.remove(quote_id);
        }
        Ok(response)
    }

    /// Verify and aggregate melt change signatures across a threshold group of matching melt
    /// responses, shared between direct `post_melt` and `get_melt_quote_status`.
    fn aggregate_melt_change_signatures(
        &self,
        first_response: &MeltQuoteResponse<String>,
        matching_responses: &[(MemberId, &MeltQuoteResponse<String>)],
        outputs: Option<&[BlindedMessage]>,
        allow_omit_unverified: bool,
        verifier: &mut RequestShareVerification<'_>,
    ) -> Result<MeltChangeOutcome, Error> {
        for (member_id, response) in matching_responses.iter().skip(1) {
            validate_melt_response_metadata(first_response, response, *member_id)?;
        }

        let Some(first_change) = first_response.change() else {
            for (member_id, response) in matching_responses {
                if response.change().is_some() {
                    return Err(Error::InvalidMintResponse(format!(
                        "member {} returned melt change when the threshold set did not",
                        member_id
                    )));
                }
            }
            return Ok(MeltChangeOutcome::NoChange);
        };

        if first_change.is_empty() {
            for (member_id, response) in matching_responses {
                match response.change() {
                    Some(change) if change.is_empty() => (),
                    _ => {
                        return Err(Error::InvalidMintResponse(format!(
                            "member {} returned mismatched empty melt change",
                            member_id
                        )));
                    }
                }
            }
            return Ok(MeltChangeOutcome::NoChange);
        }

        let Some(outputs) = outputs else {
            if allow_omit_unverified {
                // A rebuilt connector does not possess the original blinded outputs,
                // so it cannot authenticate member shares. Preserve the threshold-paid
                // status but omit unverified change. Wallet saga recovery persists the
                // exact blinded messages before submission and restores them through
                // the output-bound restore path.
                return Ok(MeltChangeOutcome::OmittedUnverified);
            }
            return Err(Error::InvalidMintResponse(
                "federation member returned melt change without requested change outputs"
                    .to_string(),
            ));
        };

        let mut change_responses = Vec::with_capacity(matching_responses.len());
        for (member_id, response) in matching_responses {
            let change = response.change().cloned().ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "member {} did not return melt change signatures",
                    member_id
                ))
            })?;
            change_responses.push((*member_id, MintResponse { signatures: change }));
        }

        let aggregate_change = verifier.aggregate(outputs, &change_responses)?;
        Ok(MeltChangeOutcome::Aggregated(aggregate_change.signatures))
    }

    pub(super) fn aggregate_melt_response_with_verifier(
        &self,
        outputs: Option<&[BlindedMessage]>,
        member_responses: &[(MemberId, MeltQuoteResponse<String>)],
        verifier: &mut RequestShareVerification<'_>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let signature_threshold =
            usize::from(self.public_config.threshold_params.signature_threshold);
        let consensus_threshold =
            usize::from(self.public_config.threshold_params.consensus_threshold);
        let matching_responses = matching_melt_quote_status_group(
            member_responses,
            signature_threshold,
            consensus_threshold,
        )
        .ok_or_else(|| Error::InvalidMintResponse("no matching threshold".to_string()))?;
        let first_response = matching_responses
            .first()
            .map(|(_, response)| *response)
            .ok_or_else(|| {
                Error::InvalidMintResponse("missing federation melt responses".to_string())
            })?;

        let mut response = first_response.clone();
        match self.aggregate_melt_change_signatures(
            first_response,
            &matching_responses,
            outputs,
            false,
            verifier,
        )? {
            MeltChangeOutcome::NoChange => Ok(response),
            MeltChangeOutcome::Aggregated(signatures) => {
                set_melt_response_change(&mut response, Some(signatures));
                Ok(response)
            }
            MeltChangeOutcome::OmittedUnverified => unreachable!("allow_omit_unverified is false"),
        }
    }

    pub(super) fn aggregate_batch_mint_quote_status_response(
        &self,
        expected_count: usize,
        member_responses: &[(MemberId, Vec<MintQuoteResponse<String>>)],
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        let threshold = usize::from(self.public_config.threshold_params.signature_threshold);
        let groups = group_by_view(member_responses, |(member_id, response)| {
            if response.len() != expected_count {
                return Err(Error::InvalidMintResponse(format!(
                    "member {} returned {} batch mint quote statuses for {} requested quotes",
                    member_id,
                    response.len(),
                    expected_count
                )));
            }
            response
                .iter()
                .map(|response| mint_quote_status_consensus_view(*member_id, response))
                .collect::<Result<Vec<_>, _>>()
        });

        first_quorum(groups, threshold)
            .and_then(|(_, members)| members.first().map(|(_, response)| response.clone()))
            .ok_or_else(|| {
                Error::InvalidMintResponse(format!(
                    "insufficient matching federation batch mint quote status responses: required {}",
                    threshold
                ))
            })
    }

    fn aggregate_melt_quote_status_response_with_verifier(
        &self,
        retained_outputs: Option<&[BlindedMessage]>,
        member_responses: &[(MemberId, MeltQuoteResponse<String>)],
        verifier: &mut RequestShareVerification<'_>,
        require_consensus_for_unpaid: bool,
    ) -> Result<(MeltQuoteResponse<String>, bool, bool), Error> {
        let signature_threshold =
            usize::from(self.public_config.threshold_params.signature_threshold);
        let consensus_threshold = if require_consensus_for_unpaid {
            usize::from(self.public_config.threshold_params.consensus_threshold)
        } else {
            signature_threshold
        };
        let matching_responses = matching_melt_quote_status_group(
            member_responses,
            signature_threshold,
            consensus_threshold,
        )
        .ok_or_else(|| {
            Error::InvalidMintResponse(format!(
                "insufficient matching federation melt quote status responses: required signature_threshold={}, consensus_threshold={}",
                signature_threshold, consensus_threshold
            ))
        })?;
        let first_response = matching_responses
            .first()
            .map(|(_, response)| *response)
            .ok_or_else(|| {
                Error::InvalidMintResponse(
                    "missing federation melt quote status responses".to_string(),
                )
            })?;

        let is_terminal_state = matches!(
            first_response.state(),
            MeltQuoteState::Paid | MeltQuoteState::Failed | MeltQuoteState::Unpaid
        );

        let mut response = first_response.clone();
        match self.aggregate_melt_change_signatures(
            first_response,
            &matching_responses,
            retained_outputs,
            true,
            verifier,
        )? {
            MeltChangeOutcome::NoChange => Ok((response, is_terminal_state, false)),
            MeltChangeOutcome::Aggregated(signatures) => {
                set_melt_response_change(&mut response, Some(signatures));
                Ok((response, true, false))
            }
            MeltChangeOutcome::OmittedUnverified => {
                set_melt_response_change(&mut response, None);
                Ok((response, false, true))
            }
        }
    }
}

pub(super) fn select_threshold_mint_quote_status(
    member_responses: &[(MemberId, MintQuoteResponse<String>)],
    threshold: usize,
) -> Option<MintQuoteResponse<String>> {
    let groups = group_by_view(member_responses, |(member_id, response)| {
        mint_quote_status_consensus_view(*member_id, response)
    });
    first_quorum(groups, threshold)
        .and_then(|(_, members)| members.first().map(|(_, response)| response.clone()))
}

fn mint_quote_status_consensus_view(
    member_id: MemberId,
    response: &MintQuoteResponse<String>,
) -> Result<serde_json::Value, Error> {
    let mut response = response.clone();
    match &mut response {
        MintQuoteResponse::Bolt11(response) => response.updated_at = 0,
        MintQuoteResponse::Bolt12(response) => response.updated_at = 0,
        MintQuoteResponse::Onchain(response) => response.updated_at = 0,
        MintQuoteResponse::Custom { response, .. } => response.updated_at = 0,
    }
    serde_json::to_value(response).map_err(|err| {
        Error::InvalidMintResponse(format!(
            "member {} returned unserializable mint quote status response: {}",
            member_id, err
        ))
    })
}

fn validate_mint_quote_response(
    request: &MintQuoteRequest,
    response: &MintQuoteResponse<String>,
) -> Result<(), Error> {
    if response.quote().is_empty()
        || response.request().is_empty()
        || response.method() != request.method()
    {
        return Err(Error::InvalidMintResponse(
            "federation member returned an unusable mint quote or a different method".to_string(),
        ));
    }
    let matches_request = match (request, response) {
        (MintQuoteRequest::Bolt11(req), MintQuoteResponse::Bolt11(resp)) => {
            resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
                && resp.amount.is_none_or(|amount| amount == req.amount)
                && (req.pubkey.is_none() || resp.pubkey == req.pubkey)
        }
        (MintQuoteRequest::Bolt12(req), MintQuoteResponse::Bolt12(resp)) => {
            resp.unit == req.unit
                && (req.amount.is_none() || resp.amount == req.amount)
                && resp.pubkey == req.pubkey
        }
        (MintQuoteRequest::Onchain(req), MintQuoteResponse::Onchain(resp)) => {
            resp.unit == req.unit && resp.pubkey == req.pubkey
        }
        (
            MintQuoteRequest::Custom {
                method,
                request: req,
            },
            MintQuoteResponse::Custom {
                method: resp_method,
                response: resp,
            },
        ) => {
            method == resp_method
                && resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
                && (req.amount.is_none() || resp.amount == req.amount)
                && (req.pubkey.is_none() || resp.pubkey == req.pubkey)
        }
        _ => false,
    };
    if !matches_request {
        return Err(Error::InvalidMintResponse(
            "federation mint quote response does not match requested terms".to_string(),
        ));
    }
    Ok(())
}

fn mint_quote_creation_matches_visible(
    created: &MintQuoteResponse<String>,
    visible: &MintQuoteResponse<String>,
) -> bool {
    match (created, visible) {
        (MintQuoteResponse::Bolt11(a), MintQuoteResponse::Bolt11(b)) => {
            a.quote == b.quote
                && a.request == b.request
                && a.amount == b.amount
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
        }
        (MintQuoteResponse::Bolt12(a), MintQuoteResponse::Bolt12(b)) => {
            a.quote == b.quote
                && a.request == b.request
                && a.amount == b.amount
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
        }
        (MintQuoteResponse::Onchain(a), MintQuoteResponse::Onchain(b)) => {
            a.quote == b.quote
                && a.request == b.request
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
        }
        (
            MintQuoteResponse::Custom {
                method: ma,
                response: a,
            },
            MintQuoteResponse::Custom {
                method: mb,
                response: b,
            },
        ) => {
            ma == mb
                && a.quote == b.quote
                && a.request == b.request
                && a.method == b.method
                && a.amount == b.amount
                && a.unit == b.unit
                && a.expiry == b.expiry
                && a.pubkey == b.pubkey
                && a.extra == b.extra
        }
        _ => false,
    }
}

fn melt_quote_create_response_from_status(
    response: MeltQuoteResponse<String>,
) -> MeltQuoteCreateResponse<String> {
    match response {
        MeltQuoteResponse::Bolt11(r) => MeltQuoteCreateResponse::Bolt11(r),
        MeltQuoteResponse::Bolt12(r) => MeltQuoteCreateResponse::Bolt12(r),
        MeltQuoteResponse::Onchain(r) => MeltQuoteCreateResponse::Onchain(r),
        MeltQuoteResponse::Custom(r) => MeltQuoteCreateResponse::Custom(r),
    }
}

fn melt_quote_creation_matches_visible(
    created: &MeltQuoteCreateResponse<String>,
    visible: &MeltQuoteCreateResponse<String>,
) -> bool {
    match (created, visible) {
        (MeltQuoteCreateResponse::Bolt11(a), MeltQuoteCreateResponse::Bolt11(b)) => {
            a.quote == b.quote
                && a.amount == b.amount
                && a.fee_reserve == b.fee_reserve
                && a.expiry == b.expiry
                && a.request == b.request
                && a.unit == b.unit
                && a.method == b.method
        }
        (MeltQuoteCreateResponse::Bolt12(a), MeltQuoteCreateResponse::Bolt12(b)) => {
            a.quote == b.quote
                && a.amount == b.amount
                && a.fee_reserve == b.fee_reserve
                && a.expiry == b.expiry
                && a.request == b.request
                && a.unit == b.unit
                && a.method == b.method
        }
        (MeltQuoteCreateResponse::Onchain(a), MeltQuoteCreateResponse::Onchain(b)) => {
            a.quote == b.quote
                && a.amount == b.amount
                && a.unit == b.unit
                && a.method == b.method
                && a.expiry == b.expiry
                && a.request == b.request
                && a.fee_options == b.fee_options
        }
        (MeltQuoteCreateResponse::Custom((ma, a)), MeltQuoteCreateResponse::Custom((mb, b))) => {
            ma == mb
                && a.quote == b.quote
                && a.method == b.method
                && a.amount == b.amount
                && a.fee_reserve == b.fee_reserve
                && a.expiry == b.expiry
                && a.request == b.request
                && a.unit == b.unit
                && a.extra == b.extra
        }
        _ => false,
    }
}

fn validate_melt_quote_response(
    request: &MeltQuoteRequest,
    response: &MeltQuoteCreateResponse<String>,
) -> Result<(), Error> {
    if response.quote().is_none_or(String::is_empty) || response.method() != request.method() {
        return Err(Error::InvalidMintResponse(
            "federation member returned an unusable melt quote or a different method".to_string(),
        ));
    }
    let matches_request = match (request, response) {
        (MeltQuoteRequest::Bolt11(req), MeltQuoteCreateResponse::Bolt11(resp)) => {
            resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
        }
        (MeltQuoteRequest::Bolt12(req), MeltQuoteCreateResponse::Bolt12(resp)) => {
            resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
        }
        (MeltQuoteRequest::Onchain(req), MeltQuoteCreateResponse::Onchain(resp)) => {
            resp.unit == req.unit && resp.amount == req.amount
        }
        (MeltQuoteRequest::Custom(req), MeltQuoteCreateResponse::Custom((resp_method, resp))) => {
            resp_method.as_str() == req.method.as_str()
                && resp.unit.as_ref().is_none_or(|unit| unit == &req.unit)
        }
        _ => false,
    };
    if !matches_request {
        return Err(Error::InvalidMintResponse(
            "federation melt quote response does not match requested terms".to_string(),
        ));
    }

    Ok(())
}

fn validate_melt_response_metadata(
    expected: &MeltQuoteResponse<String>,
    response: &MeltQuoteResponse<String>,
    member_id: MemberId,
) -> Result<(), Error> {
    if expected.method() != response.method()
        || expected.quote() != response.quote()
        || expected.amount() != response.amount()
        || expected.fee_reserve() != response.fee_reserve()
        || expected.state() != response.state()
        || expected.payment_proof() != response.payment_proof()
        || expected.request() != response.request()
        || expected.unit() != response.unit()
    {
        return Err(Error::InvalidMintResponse(format!(
            "member {} returned mismatched melt response metadata",
            member_id
        )));
    }

    Ok(())
}

fn melt_quote_status_view(response: &MeltQuoteResponse<String>) -> MeltQuoteStatusView {
    let change = response.change().map(|signatures| {
        signatures
            .iter()
            .map(|signature| MeltChangeSignatureView {
                amount: signature.amount,
                keyset_id: signature.keyset_id,
                has_dleq: signature.dleq.is_some(),
            })
            .collect()
    });

    MeltQuoteStatusView {
        method: response.method(),
        quote: response.quote().clone(),
        amount: response.amount(),
        fee_reserve: response.fee_reserve(),
        state: response.state(),
        payment_proof: response.payment_proof().map(ToOwned::to_owned),
        request: response.request().map(ToOwned::to_owned),
        unit: response.unit(),
        change,
    }
}

fn matching_melt_quote_status_group(
    responses: &[(MemberId, MeltQuoteResponse<String>)],
    signature_threshold: usize,
    consensus_threshold: usize,
) -> Option<Vec<(MemberId, &MeltQuoteResponse<String>)>> {
    let groups = group_by_view(
        responses
            .iter()
            .map(|(member_id, response)| (*member_id, response)),
        |(_, response)| Ok(melt_quote_status_view(response)),
    );

    let has_pending_quorum = groups.iter().any(|(view, members)| {
        view.state == MeltQuoteState::Pending && members.len() >= signature_threshold
    });

    groups
        .into_iter()
        .filter(|(view, members)| match view.state {
            MeltQuoteState::Paid | MeltQuoteState::Pending => members.len() >= signature_threshold,
            MeltQuoteState::Failed | MeltQuoteState::Unpaid => {
                !has_pending_quorum && members.len() >= consensus_threshold
            }
            MeltQuoteState::Unknown => members.len() >= consensus_threshold,
        })
        .max_by_key(|(view, _)| match view.state {
            MeltQuoteState::Paid => 4,
            MeltQuoteState::Failed => 3,
            MeltQuoteState::Pending => 2,
            MeltQuoteState::Unpaid => 1,
            MeltQuoteState::Unknown => 0,
        })
        .map(|(_, members)| members)
}

fn set_melt_response_change(
    response: &mut MeltQuoteResponse<String>,
    change: Option<Vec<BlindSignature>>,
) {
    match response {
        MeltQuoteResponse::Bolt11(response) => {
            response.change = change;
        }
        MeltQuoteResponse::Bolt12(response) => {
            response.change = change;
        }
        MeltQuoteResponse::Onchain(response) => {
            response.change = change;
        }
        MeltQuoteResponse::Custom((_, response)) => {
            response.change = change;
        }
    }
}
