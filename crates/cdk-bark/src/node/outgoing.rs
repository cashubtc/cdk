//! Consensus-stepped outgoing Bark execution and local checkpoint projection.

use std::collections::BTreeSet;
use std::str::FromStr;

use cdk::federation::{
    federation_bark_signer_set_for_attempt, FederationAlephBftError, FederationBarkActionKind,
    FederationBarkActionRecord, FederationBarkDigest, FederationBarkEvidencePhase,
    FederationBarkMemberObservation, FederationBarkObservationStatus, FederationBarkOperation,
    FederationBarkSemanticPhase, FederationError, FederationJournalAppendOutcome,
    FederationJournalEntry, FederationOperationEnvelope, FederationOperationId,
    FederationOperationStatus, FederationPaymentAdvancement, FederationPaymentObservationContext,
    FederationSubmitOperationResponse, MemberId,
};
use cdk::mint::{MeltQuote, QuoteId};
use cdk::nuts::MeltQuoteState;
use cdk_common::database::mint::FederationJournalEntryKey;

use super::evidence::{collect_bark_evidence_certificate, scheduled_bark_evidence_collector_round};
use super::observer::{
    bark_outgoing_terminal_pending_wait, is_selected_bark_observer, required_bark_result_observers,
    unselected_bark_observer_wait,
};
use super::FederatedBarkNode;
use crate::IndexedBarkProjection;

fn matching_observers(
    projection: &IndexedBarkProjection,
    expected: &FederationBarkMemberObservation,
) -> BTreeSet<MemberId> {
    projection
        .observations_for_action(expected.action_id)
        .filter_map(|record| match &record.operation {
            FederationBarkOperation::MemberObservation(existing)
                if existing.action_id == expected.action_id
                    && existing.status == expected.status
                    && existing.payment_hash == expected.payment_hash
                    && existing.source_scope == expected.source_scope
                    && existing.amount == expected.amount
                    && existing.fee == expected.fee
                    && existing.result_hash == expected.result_hash =>
            {
                Some(existing.observer)
            }
            _ => None,
        })
        .collect()
}

fn matching_observer_count(
    projection: &IndexedBarkProjection,
    action_id: cdk::federation::FederationBarkActionId,
    status: FederationBarkObservationStatus,
    result_hash: Option<FederationBarkDigest>,
) -> usize {
    projection
        .observations_for_action(action_id)
        .filter_map(|record| match &record.operation {
            FederationBarkOperation::MemberObservation(observation)
                if observation.action_id == action_id
                    && observation.status == status
                    && result_hash.is_none_or(|expected| observation.result_hash == expected) =>
            {
                Some(matching_observers(projection, observation).len())
            }
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn send_needs_initiation(status: &crate::FederatedBarkSendTerminalStatus) -> bool {
    matches!(status, crate::FederatedBarkSendTerminalStatus::Missing)
}

/// Whether the actor may skip the initial `observe_lightning_send_terminal`
/// probe and call `initiate_lightning_send` directly.
///
/// Only permitted on the first pass (`observer_fallback_round == 0`,
/// `next_epoch == 1`) by the accepted actor immediately after this process
/// finalized `SendHtlcsCosigned`. After any restart, on any retry, or on any
/// fallback observer, `freshly_cosigned_locally` is `false` and the observer
/// still probes first and requires a typed `Missing` status before initiation
/// (`docs/federation/payment-trust-model.md`).
fn should_skip_initial_send_probe(
    observer_fallback_round: u32,
    plan_actor: MemberId,
    local_member: MemberId,
    next_epoch: u64,
    freshly_cosigned_locally: bool,
) -> bool {
    observer_fallback_round == 0
        && plan_actor == local_member
        && next_epoch == 1
        && freshly_cosigned_locally
}

/// Advance one accepted pending melt by at most one consensus-visible phase.
pub async fn advance_federated_bark_melt_quote(
    state: &dyn FederatedBarkNode,
    quote_id: &QuoteId,
    observer_fallback_round: u32,
    wait_for_backend_update: bool,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    advance_federated_bark_melt_quote_inner(
        state,
        quote_id,
        observer_fallback_round,
        None,
        wait_for_backend_update,
    )
    .await
}

struct OutgoingSendContext<'a> {
    state: &'a dyn FederatedBarkNode,
    runtime: &'a crate::FederatedBarkRuntime,
    quote: &'a MeltQuote,
    projection: &'a IndexedBarkProjection,
    action: &'a FederationBarkActionRecord,
    plan_entry: &'a FederationJournalEntry,
}

async fn advance_federated_bark_melt_quote_inner(
    state: &dyn FederatedBarkNode,
    quote_id: &QuoteId,
    observer_fallback_round: u32,
    collector_fallback_round_override: Option<u32>,
    wait_for_backend_update: bool,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let runtime = state.bark_runtime().ok_or(cdk::Error::Internal)?;
    let quote = state
        .mint()
        .localstore()
        .get_melt_quote(quote_id)
        .await?
        .ok_or(cdk::Error::UnknownQuote)?;
    if quote.state != MeltQuoteState::Pending {
        return Ok(FederationPaymentAdvancement::Complete);
    }
    let projection_timer = super::latency::FederationLatencyTimer::start(
        super::latency::FederationLatencyCorrelation::Quote,
        quote_id.to_string(),
        super::latency::BARK_BACKEND,
        super::latency::FederationLatencyDirection::Outgoing,
        super::latency::BARK_PROJECTION_READY,
    );
    // Accepted actions must remain recoverable when an earlier external action
    // requires recovery. The recovery gate still requires complete local replay.
    let projection_result =
        super::projection::federation_bark_recovery_indexed_projection(state, runtime).await;
    projection_timer.finish(super::latency::FederationLatencyOutcome::from_success(
        projection_result.is_ok(),
    ));
    let projection = projection_result.map_err(super::projection::projection_error)?;
    let quote_label = quote_id.to_string();
    let existing_action = projection.actions_for_quote(&quote_label).find(|action| {
        matches!(
            action.phase,
            FederationBarkSemanticPhase::SendPlanned
                | FederationBarkSemanticPhase::SendHtlcsCosigned
                | FederationBarkSemanticPhase::PaymentSucceeded
                | FederationBarkSemanticPhase::PaymentFailed
                | FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RevocationCompleted
                | FederationBarkSemanticPhase::SigningAttemptAdvanced
        )
    });

    if let Some(action) = existing_action {
        let snapshot = projection.snapshot();
        let effective_phase = action.effective_phase();
        let plan_entry = send_transition_entry(
            state,
            &projection,
            action.action_id,
            FederationBarkSemanticPhase::SendPlanned,
        )
        .await?;
        let FederationBarkOperation::ActionPlan(plan) =
            super::bark_operation(&plan_entry.envelope.operation)?
        else {
            return Err(cdk::Error::Internal);
        };
        runtime
            .apply_lightning_send_plan(&quote, snapshot, &plan)
            .await
            .map_err(|error| {
                error.into_federation_error("apply outgoing plan", Some(plan_entry.operation_id))
            })?;

        let htlc_entry = if matches!(
            effective_phase,
            FederationBarkSemanticPhase::SendHtlcsCosigned
                | FederationBarkSemanticPhase::PaymentSucceeded
                | FederationBarkSemanticPhase::PaymentFailed
                | FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RevocationCompleted
        ) {
            let entry = send_transition_entry(
                state,
                &projection,
                action.action_id,
                FederationBarkSemanticPhase::SendHtlcsCosigned,
            )
            .await?;
            runtime
                .apply_lightning_send_htlcs(&quote, snapshot, &plan_entry, &entry)
                .await
                .map_err(|error| {
                    error.into_federation_error(
                        "apply outgoing HTLCs",
                        Some(plan_entry.operation_id),
                    )
                })?;
            Some(entry)
        } else {
            None
        };

        let failed_entry = if matches!(
            effective_phase,
            FederationBarkSemanticPhase::PaymentFailed
                | FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RevocationCompleted
        ) {
            let entry = send_transition_entry(
                state,
                &projection,
                action.action_id,
                FederationBarkSemanticPhase::PaymentFailed,
            )
            .await?;
            // `PaymentFailed` is the input to the accepted revocation flow, not
            // itself a runtime failure. Degrading here would make the readiness
            // gate reject the projection needed to propose that revocation.
            runtime
                .apply_lightning_send_failed(&quote, snapshot, &plan_entry, &entry)
                .await
                .map_err(|error| {
                    error.into_federation_error(
                        "apply failed outgoing payment",
                        Some(plan_entry.operation_id),
                    )
                })?;
            Some(entry)
        } else {
            None
        };

        let revocation_plan_entry = if matches!(
            effective_phase,
            FederationBarkSemanticPhase::RevocationPlanned
                | FederationBarkSemanticPhase::RevocationCompleted
        ) {
            Some(
                send_transition_entry(
                    state,
                    &projection,
                    action.action_id,
                    FederationBarkSemanticPhase::RevocationPlanned,
                )
                .await?,
            )
        } else {
            None
        };

        let ctx = OutgoingSendContext {
            state,
            runtime,
            quote: &quote,
            projection: &projection,
            action,
            plan_entry: &plan_entry,
        };
        return match effective_phase {
            FederationBarkSemanticPhase::SendPlanned => {
                advance_send_planned(&ctx, observer_fallback_round).await
            }
            FederationBarkSemanticPhase::SendHtlcsCosigned => {
                advance_send_htlcs_cosigned(
                    &ctx,
                    htlc_entry.as_ref().ok_or(cdk::Error::Internal)?,
                    observer_fallback_round,
                    collector_fallback_round_override,
                    wait_for_backend_update,
                )
                .await
            }
            FederationBarkSemanticPhase::PaymentSucceeded => advance_payment_succeeded(&ctx).await,
            FederationBarkSemanticPhase::PaymentFailed => {
                advance_payment_failed(
                    &ctx,
                    failed_entry.as_ref().ok_or(cdk::Error::Internal)?,
                    observer_fallback_round,
                )
                .await
            }
            FederationBarkSemanticPhase::RevocationPlanned => {
                advance_revocation_planned(
                    &ctx,
                    revocation_plan_entry.as_ref().ok_or(cdk::Error::Internal)?,
                    observer_fallback_round,
                )
                .await
            }
            FederationBarkSemanticPhase::RevocationCompleted => {
                advance_revocation_completed(
                    &ctx,
                    revocation_plan_entry.as_ref().ok_or(cdk::Error::Internal)?,
                    observer_fallback_round,
                )
                .await
            }
            _ => Err(cdk::Error::Internal),
        };
    }

    propose_new_lightning_send(
        state,
        runtime,
        quote_id,
        &quote,
        &projection,
        observer_fallback_round,
    )
    .await
}

async fn advance_send_planned(
    ctx: &OutgoingSendContext<'_>,
    observer_fallback_round: u32,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = ctx
        .state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    if ctx.action.actor != federation.member_id() {
        return super::custody_attempt::submit_bark_actor_failover(
            ctx.state,
            ctx.action,
            ctx.plan_entry,
            None,
            observer_fallback_round,
            "advance outgoing execution actor",
        )
        .await;
    }
    let authorization_entry = super::custody_attempt::accepted_bark_custody_authorization(
        ctx.state.mint(),
        ctx.projection,
        ctx.action,
        ctx.plan_entry,
    )
    .await?;
    let htlc_timer = super::latency::FederationLatencyTimer::start(
        super::latency::FederationLatencyCorrelation::Action,
        ctx.action.action_id.to_string(),
        super::latency::BARK_BACKEND,
        super::latency::FederationLatencyDirection::Outgoing,
        super::latency::BARK_HTLC_COSIGNING,
    );
    let htlc_result = ctx
        .runtime
        .execute_lightning_send_htlcs(
            ctx.quote,
            ctx.projection.snapshot(),
            ctx.plan_entry,
            &authorization_entry,
        )
        .await;
    htlc_timer.finish(super::latency::FederationLatencyOutcome::from_success(
        htlc_result.is_ok(),
    ));
    let transition = match htlc_result {
        Ok(transition) => transition,
        Err(crate::Error::CustodySignerUnavailable) => {
            return super::custody_attempt::submit_bark_signing_retry(
                ctx.state,
                ctx.action,
                ctx.plan_entry,
                "advance outgoing signing attempt",
            )
            .await;
        }
        Err(error) => {
            return Err(error
                .into_federation_error("execute outgoing HTLCs", Some(ctx.plan_entry.operation_id))
                .into())
        }
    };
    let advancement = submit_bark_operation(
        ctx.state,
        federation.operation_envelope(super::bark_federation_operation(
            FederationBarkOperation::ActionTransition(transition),
        )?),
    )
    .await?;
    ctx.runtime
        .mark_send_htlcs_freshly_cosigned(ctx.action.action_id);
    Ok(advancement)
}

async fn observe_send_terminal_timed(
    ctx: &OutgoingSendContext<'_>,
    htlcs: &FederationJournalEntry,
    next_epoch: u64,
    wait_for_backend_update: bool,
) -> Result<crate::FederatedBarkSendTerminalStatus, cdk::Error> {
    let terminal_timer = super::latency::FederationLatencyTimer::start(
        super::latency::FederationLatencyCorrelation::Action,
        ctx.action.action_id.to_string(),
        super::latency::BARK_BACKEND,
        super::latency::FederationLatencyDirection::Outgoing,
        if wait_for_backend_update {
            super::latency::BARK_LIGHTNING_SERVER_WAIT
        } else {
            super::latency::BARK_LIGHTNING_TERMINAL_POLL
        },
    );
    let status_result = ctx
        .runtime
        .observe_lightning_send_terminal(
            ctx.quote,
            ctx.projection.snapshot(),
            ctx.plan_entry,
            htlcs,
            next_epoch,
            wait_for_backend_update,
        )
        .await;
    let terminal_outcome = match &status_result {
        Ok(crate::FederatedBarkSendTerminalStatus::Pending)
        | Ok(crate::FederatedBarkSendTerminalStatus::Missing) => {
            super::latency::FederationLatencyOutcome::Pending
        }
        Ok(_) => super::latency::FederationLatencyOutcome::Success,
        Err(_) => super::latency::FederationLatencyOutcome::Error,
    };
    terminal_timer.finish(terminal_outcome);
    status_result.map_err(|error| {
        error
            .into_federation_error(
                "observe outgoing payment",
                Some(ctx.plan_entry.operation_id),
            )
            .into()
    })
}

async fn advance_send_htlcs_cosigned(
    ctx: &OutgoingSendContext<'_>,
    htlcs: &FederationJournalEntry,
    observer_fallback_round: u32,
    collector_fallback_round_override: Option<u32>,
    wait_for_backend_update: bool,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = ctx
        .state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    let public_config = federation.public_config();
    let threshold = usize::from(public_config.threshold_params.signature_threshold);
    let success_required = required_bark_result_observers(
        public_config.threshold_params.signature_threshold,
        public_config
            .payment_verification_policy(FederationPaymentObservationContext::MeltQuote)
            .required_matching_observations(),
    );
    let failed_observer_count = matching_observer_count(
        ctx.projection,
        ctx.action.action_id,
        FederationBarkObservationStatus::Failed,
        None,
    );
    if failed_observer_count >= threshold {
        if ctx.action.actor != federation.member_id() && observer_fallback_round == 0 {
            return Ok(FederationPaymentAdvancement::AwaitingObserverFallback);
        }
        let transition = ctx
            .runtime
            .finalize_lightning_send_failure(ctx.plan_entry, htlcs)
            .map_err(|error| {
                error.into_federation_error(
                    "finalize outgoing failure",
                    Some(ctx.plan_entry.operation_id),
                )
            })?;
        return submit_bark_operation(
            ctx.state,
            federation.operation_envelope(super::bark_federation_operation(
                FederationBarkOperation::ActionTransition(transition),
            )?),
        )
        .await;
    }
    let already_reported_failure = ctx
        .projection
        .observations_for_action(ctx.action.action_id)
        .any(|record| {
            matches!(
                &record.operation,
                FederationBarkOperation::MemberObservation(observation)
                    if observation.action_id == ctx.action.action_id
                        && observation.observer == federation.member_id()
                        && observation.status == FederationBarkObservationStatus::Failed
            )
        });
    if already_reported_failure {
        return Ok(FederationPaymentAdvancement::AwaitingFederationEvidence);
    }
    if !is_selected_bark_observer(
        public_config.members.keys().copied(),
        ctx.action.actor,
        federation.member_id(),
        success_required,
        observer_fallback_round,
    ) {
        return Ok(FederationPaymentAdvancement::AwaitingObserverFallback);
    }
    let next_epoch = ctx
        .projection
        .next_observation_epoch(ctx.action.action_id, federation.member_id())
        .ok_or(cdk::Error::Internal)?;
    let skip_initial_probe = should_skip_initial_send_probe(
        observer_fallback_round,
        ctx.action.actor,
        federation.member_id(),
        next_epoch,
        ctx.runtime
            .take_send_htlcs_freshly_cosigned(ctx.action.action_id),
    );
    let mut status = if skip_initial_probe {
        crate::FederatedBarkSendTerminalStatus::Missing
    } else {
        // A peer may have initiated this exact accepted payment while the actor
        // still has an HTLC-only local checkpoint. Observe terminal state before
        // retrying initiation, including on actor after a restart or fallback.
        observe_send_terminal_timed(ctx, htlcs, next_epoch, wait_for_backend_update).await?
    };
    if send_needs_initiation(&status) {
        let initiation_timer = super::latency::FederationLatencyTimer::start(
            super::latency::FederationLatencyCorrelation::Action,
            ctx.action.action_id.to_string(),
            super::latency::BARK_BACKEND,
            super::latency::FederationLatencyDirection::Outgoing,
            super::latency::BARK_LIGHTNING_INITIATION,
        );
        let initiation_result = ctx
            .runtime
            .initiate_lightning_send(ctx.quote, ctx.projection.snapshot(), ctx.plan_entry, htlcs)
            .await;
        initiation_timer.finish(super::latency::FederationLatencyOutcome::from_success(
            initiation_result.is_ok(),
        ));
        initiation_result.map_err(|error| {
            error.into_federation_error(
                "initiate outgoing payment",
                Some(ctx.plan_entry.operation_id),
            )
        })?;
        status =
            observe_send_terminal_timed(ctx, htlcs, next_epoch, wait_for_backend_update).await?;
    }
    match status {
        crate::FederatedBarkSendTerminalStatus::Pending
        | crate::FederatedBarkSendTerminalStatus::Missing => Ok(if wait_for_backend_update {
            FederationPaymentAdvancement::AwaitingBackendNotification
        } else {
            bark_outgoing_terminal_pending_wait(
                ctx.action.actor,
                federation.member_id(),
                failed_observer_count,
                observer_fallback_round,
            )
        }),
        crate::FederatedBarkSendTerminalStatus::Succeeded(mut transition) => {
            let validation_timer = super::latency::FederationLatencyTimer::start(
                super::latency::FederationLatencyCorrelation::Action,
                ctx.action.action_id.to_string(),
                super::latency::BARK_BACKEND,
                super::latency::FederationLatencyDirection::Outgoing,
                super::latency::BARK_RESULT_VALIDATION,
            );
            let observation_result = ctx
                .runtime
                .attest_lightning_send_succeeded_candidate(
                    ctx.quote,
                    ctx.projection.snapshot(),
                    ctx.plan_entry,
                    htlcs,
                    &transition,
                    next_epoch,
                )
                .await;
            validation_timer.finish(super::latency::FederationLatencyOutcome::from_success(
                observation_result.is_ok(),
            ));
            let observation = observation_result.map_err(|error| {
                error.into_federation_error(
                    "validate outgoing success",
                    Some(ctx.plan_entry.operation_id),
                )
            })?;
            let required = u16::try_from(success_required).map_err(|_| cdk::Error::Internal)?;
            let collector_fallback_round = outgoing_evidence_collector_round(
                observer_fallback_round,
                collector_fallback_round_override,
                required,
            );
            let certificate = collect_bark_evidence_certificate(
                ctx.state,
                ctx.action.action_id,
                ctx.action.actor,
                FederationBarkEvidencePhase::SendSucceeded,
                htlcs.operation_id,
                transition.attempt,
                &observation,
                required,
                collector_fallback_round,
                super::latency::FederationLatencyDirection::Outgoing,
            )
            .await?;
            let Some(certificate) = certificate else {
                return Ok(FederationPaymentAdvancement::AwaitingFederationEvidence);
            };
            transition.evidence_certificate = Some(Box::new(certificate));
            submit_bark_operation(
                ctx.state,
                federation.operation_envelope(super::bark_federation_operation(
                    FederationBarkOperation::ActionTransition(*transition),
                )?),
            )
            .await
        }
        crate::FederatedBarkSendTerminalStatus::Failed(observation) => {
            submit_bark_operation(
                ctx.state,
                federation.operation_envelope(super::bark_federation_operation(
                    FederationBarkOperation::MemberObservation(observation),
                )?),
            )
            .await
        }
    }
}

async fn advance_payment_succeeded(
    ctx: &OutgoingSendContext<'_>,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = ctx
        .state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    let success_entry = send_transition_entry(
        ctx.state,
        ctx.projection,
        ctx.action.action_id,
        FederationBarkSemanticPhase::PaymentSucceeded,
    )
    .await?;
    let FederationBarkOperation::ActionTransition(_) =
        super::bark_operation(&success_entry.envelope.operation)?
    else {
        return Err(cdk::Error::Internal);
    };
    let next_epoch = ctx
        .projection
        .next_observation_epoch(ctx.action.action_id, federation.member_id())
        .ok_or(cdk::Error::Internal)?;
    let validation_timer = super::latency::FederationLatencyTimer::start(
        super::latency::FederationLatencyCorrelation::Action,
        ctx.action.action_id.to_string(),
        super::latency::BARK_BACKEND,
        super::latency::FederationLatencyDirection::Outgoing,
        super::latency::BARK_RESULT_VALIDATION,
    );
    let apply_result = ctx
        .runtime
        .apply_lightning_send_succeeded(
            ctx.quote,
            ctx.projection.snapshot(),
            ctx.plan_entry,
            &success_entry,
            next_epoch,
        )
        .await;
    validation_timer.finish(super::latency::FederationLatencyOutcome::from_success(
        apply_result.is_ok(),
    ));
    apply_result.map_err(|error| {
        error.into_federation_error("apply outgoing success", Some(success_entry.operation_id))
    })?;
    Ok(FederationPaymentAdvancement::Complete)
}

async fn advance_payment_failed(
    ctx: &OutgoingSendContext<'_>,
    failed_entry: &FederationJournalEntry,
    observer_fallback_round: u32,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = ctx
        .state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    if ctx.action.actor != federation.member_id() && observer_fallback_round == 0 {
        return Ok(FederationPaymentAdvancement::AwaitingObserverFallback);
    }
    let revocation = ctx
        .runtime
        .propose_failed_send_revocation(ctx.projection.snapshot(), ctx.plan_entry, failed_entry)
        .map_err(|error| {
            error.into_federation_error(
                "plan outgoing revocation",
                Some(ctx.plan_entry.operation_id),
            )
        })?;
    submit_bark_operation(
        ctx.state,
        federation.operation_envelope(super::bark_federation_operation(
            FederationBarkOperation::ActionPlan(revocation),
        )?),
    )
    .await
}

async fn advance_revocation_planned(
    ctx: &OutgoingSendContext<'_>,
    revocation_plan_entry: &FederationJournalEntry,
    observer_fallback_round: u32,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = ctx
        .state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    if ctx.action.actor != federation.member_id() {
        return super::custody_attempt::submit_bark_actor_failover(
            ctx.state,
            ctx.action,
            revocation_plan_entry,
            None,
            observer_fallback_round,
            "advance revocation execution actor",
        )
        .await;
    }
    let authorization_entry = super::custody_attempt::accepted_bark_custody_authorization(
        ctx.state.mint(),
        ctx.projection,
        ctx.action,
        revocation_plan_entry,
    )
    .await?;
    let transition = match ctx
        .runtime
        .execute_failed_send_revocation(
            ctx.quote,
            ctx.projection.snapshot(),
            ctx.plan_entry,
            revocation_plan_entry,
            &authorization_entry,
        )
        .await
    {
        Ok(transition) => transition,
        Err(crate::Error::CustodySignerUnavailable) => {
            return super::custody_attempt::submit_bark_signing_retry(
                ctx.state,
                ctx.action,
                revocation_plan_entry,
                "advance revocation signing attempt",
            )
            .await;
        }
        Err(error) => {
            ctx.runtime
                .mark_degraded(crate::FederatedBarkDegradedReason::RecoveryRequired)
                .await;
            tracing::warn!(
                action_id = %ctx.action.action_id,
                error = %error,
                "accepted Bark revocation remains recovery-required"
            );
            return Ok(FederationPaymentAdvancement::AwaitingExternalEvidence);
        }
    };
    submit_bark_operation(
        ctx.state,
        federation.operation_envelope(super::bark_federation_operation(
            FederationBarkOperation::ActionTransition(transition),
        )?),
    )
    .await
}

async fn advance_revocation_completed(
    ctx: &OutgoingSendContext<'_>,
    revocation_plan_entry: &FederationJournalEntry,
    observer_fallback_round: u32,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = ctx
        .state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    let completed_entry = send_transition_entry(
        ctx.state,
        ctx.projection,
        ctx.action.action_id,
        FederationBarkSemanticPhase::RevocationCompleted,
    )
    .await?;
    let FederationBarkOperation::ActionTransition(completed) =
        super::bark_operation(&completed_entry.envelope.operation)?
    else {
        return Err(cdk::Error::Internal);
    };
    let already_observed = ctx
        .projection
        .observations_for_action(ctx.action.action_id)
        .any(|record| {
            matches!(
                &record.operation,
                FederationBarkOperation::MemberObservation(observation)
                    if observation.action_id == ctx.action.action_id
                        && observation.observer == federation.member_id()
                        && observation.status == FederationBarkObservationStatus::Failed
                        && observation.result_hash == completed.result_hash
            )
        });
    if already_observed {
        return Ok(FederationPaymentAdvancement::AwaitingFederationEvidence);
    }
    let public_config = federation.public_config();
    let required = required_bark_result_observers(
        public_config.threshold_params.signature_threshold,
        public_config
            .payment_verification_policy(FederationPaymentObservationContext::MeltQuote)
            .required_matching_observations(),
    );
    let matching_observers = matching_observer_count(
        ctx.projection,
        ctx.action.action_id,
        FederationBarkObservationStatus::Failed,
        Some(completed.result_hash),
    );
    if matching_observers >= required {
        return Ok(FederationPaymentAdvancement::AwaitingFederationEvidence);
    }
    if !is_selected_bark_observer(
        public_config.members.keys().copied(),
        ctx.action.actor,
        federation.member_id(),
        required,
        observer_fallback_round,
    ) {
        return Ok(unselected_bark_observer_wait(matching_observers > 0));
    }
    let next_epoch = ctx
        .projection
        .next_observation_epoch(ctx.action.action_id, federation.member_id())
        .ok_or(cdk::Error::Internal)?;
    let observation = match ctx
        .runtime
        .apply_failed_send_revocation(
            ctx.quote,
            ctx.projection.snapshot(),
            ctx.plan_entry,
            revocation_plan_entry,
            &completed_entry,
            next_epoch,
        )
        .await
    {
        Ok(observation) => observation,
        Err(error) => {
            ctx.runtime
                .mark_degraded(crate::FederatedBarkDegradedReason::RecoveryRequired)
                .await;
            tracing::error!(
                action_id = %ctx.action.action_id,
                error = %error,
                "accepted Bark revocation result could not be validated locally"
            );
            return Ok(FederationPaymentAdvancement::AwaitingExternalEvidence);
        }
    };
    ctx.runtime
        .clear_degraded(crate::FederatedBarkDegradedReason::RecoveryRequired)
        .await;
    submit_bark_operation(
        ctx.state,
        federation.operation_envelope(super::bark_federation_operation(
            FederationBarkOperation::MemberObservation(observation),
        )?),
    )
    .await
}

async fn propose_new_lightning_send(
    state: &dyn FederatedBarkNode,
    runtime: &std::sync::Arc<crate::FederatedBarkRuntime>,
    quote_id: &QuoteId,
    quote: &MeltQuote,
    projection: &IndexedBarkProjection,
    observer_fallback_round: u32,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let federation = state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    if is_unplanned_bark_melt_expired(quote) {
        return abort_expired_unplanned_bark_melt(state, federation, quote).await;
    }
    // Recovery permission never authorizes planning a new external payment.
    runtime
        .ensure_ready(projection.frontier().unwrap_or(0))
        .await
        .map_err(|error| error.into_federation_error("verify outgoing readiness", None))?;

    let saga = state
        .mint()
        .localstore()
        .get_melt_saga_by_quote_id(quote_id)
        .await?
        .ok_or(cdk::Error::Internal)?;
    let predecessor_operation_id = FederationOperationId::from_str(
        saga.federation_operation_id
            .as_deref()
            .ok_or(cdk::Error::Internal)?,
    )?;
    let actor = state
        .mint()
        .federation_melt_payment_actor(predecessor_operation_id)
        .await?;
    if actor != federation.member_id() {
        return Ok(if observer_fallback_round == 0 {
            FederationPaymentAdvancement::AwaitingObserverFallback
        } else {
            FederationPaymentAdvancement::AwaitingFederationEvidence
        });
    }
    let signer_set = federation_bark_signer_set_for_attempt(federation.public_config(), 1)?;
    let plan_timer = super::latency::FederationLatencyTimer::start(
        super::latency::FederationLatencyCorrelation::Quote,
        quote_id.to_string(),
        super::latency::BARK_BACKEND,
        super::latency::FederationLatencyDirection::Outgoing,
        super::latency::BARK_SEND_PLAN_PREPARATION,
    );
    let expires_at = match runtime.lightning_send_expiry_height().await {
        Ok(expires_at) => expires_at,
        Err(_) => {
            plan_timer.finish(super::latency::FederationLatencyOutcome::Error);
            return Err(cdk::Error::InvalidPaymentRequest);
        }
    };
    let plan_result = runtime
        .propose_lightning_send(
            quote,
            predecessor_operation_id,
            projection.snapshot(),
            crate::FederatedBarkSendProposal {
                actor,
                signer_set,
                attempt: 1,
                expires_at,
            },
        )
        .map_err(|_| cdk::Error::InvalidPaymentRequest);
    plan_timer.finish(super::latency::FederationLatencyOutcome::from_success(
        plan_result.is_ok(),
    ));
    let plan = plan_result?;
    if plan.kind() != FederationBarkActionKind::LightningSend {
        return Err(cdk::Error::Internal);
    }
    let envelope = federation.operation_envelope(super::bark_federation_operation(
        FederationBarkOperation::ActionPlan(plan.clone()),
    )?);
    state.submit_envelope(envelope).await?.ensure_accepted()?;

    let accepted_projection =
        super::projection::federation_bark_recovery_indexed_projection(state, runtime)
            .await
            .map_err(super::projection::projection_error)?;
    if let Err(error) = runtime
        .apply_lightning_send_plan(quote, accepted_projection.snapshot(), &plan)
        .await
    {
        runtime
            .mark_degraded(crate::FederatedBarkDegradedReason::ProjectionInvalid)
            .await;
        tracing::error!(
            action_id = %plan.action_id,
            error = %error,
            "accepted Bark send plan could not be materialized locally"
        );
    }
    Ok(FederationPaymentAdvancement::Progressed)
}

fn is_unplanned_bark_melt_expired(quote: &MeltQuote) -> bool {
    let now = cdk_common::util::unix_time();
    if quote.expiry > 0 && now >= quote.expiry {
        return true;
    }
    if let cdk_common::mint::MeltPaymentRequest::Bolt11 { bolt11 } = &quote.request {
        if bolt11
            .expires_at()
            .is_some_and(|expires_at| now >= expires_at.as_secs())
        {
            return true;
        }
    }
    false
}

async fn abort_expired_unplanned_bark_melt(
    state: &dyn FederatedBarkNode,
    federation: &cdk::mint::FederationRuntimeConfig,
    quote: &MeltQuote,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    let quote_key = quote.id.to_string();
    let already_observed_failed = state
        .mint()
        .localstore()
        .get_federation_payment_observations(
            cdk_common::database::mint::FederationPaymentObservationSelection::Live {
                context: FederationPaymentObservationContext::MeltQuote,
                quote: &quote_key,
            },
        )
        .await?
        .into_iter()
        .any(|stored| {
            matches!(
                stored.record.observation,
                cdk::federation::FederationPaymentObservation::MeltQuote(obs)
                    if obs.observer == federation.member_id()
                        && obs.state == MeltQuoteState::Failed
            )
        });
    if already_observed_failed {
        return Ok(FederationPaymentAdvancement::AwaitingFederationEvidence);
    }
    let observation = cdk::federation::FederationMeltQuotePaymentObservation {
        quote: quote_key,
        observer: federation.member_id(),
        method: quote.payment_method.clone(),
        state: MeltQuoteState::Failed,
        amount: quote.amount().into(),
        fee_reserve: quote.fee_reserve().into(),
        total_spent: None,
        payment_id: quote.request_lookup_id.clone(),
        payment_proof: None,
    };
    let envelope = federation.operation_envelope(
        cdk::federation::FederationOperation::MeltQuotePayment(observation),
    );
    submit_bark_operation(state, envelope).await
}

fn outgoing_evidence_collector_round(
    observer_fallback_round: u32,
    collector_fallback_round_override: Option<u32>,
    required: u16,
) -> u32 {
    collector_fallback_round_override.unwrap_or_else(|| {
        scheduled_bark_evidence_collector_round(observer_fallback_round, required)
    })
}

/// Advance a melt quote after a peer delivered Bark evidence, without waiting
/// for a backend update.
pub async fn advance_federated_bark_melt_quote_from_evidence_delivery(
    state: &dyn FederatedBarkNode,
    quote_id: &QuoteId,
    collector_fallback_round: u32,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    advance_federated_bark_melt_quote_inner(
        state,
        quote_id,
        collector_fallback_round,
        Some(collector_fallback_round),
        false,
    )
    .await
}

fn validate_bark_melt_submit_response(
    response: &FederationSubmitOperationResponse,
    operation_id: FederationOperationId,
) -> Result<(), cdk::Error> {
    response.validate(operation_id)?;
    if response.outcome.entry().status() == FederationOperationStatus::Rejected {
        if let Some(rejection) = response.outcome.entry().rejection().cloned() {
            return Err(cdk::Error::from(rejection));
        }
    }
    response.ensure_accepted()?;
    Ok(())
}

fn handle_bark_melt_group_responses(
    quote_id: &QuoteId,
    melt_operation_id: FederationOperationId,
    responses: &[FederationSubmitOperationResponse],
) -> Result<FederationSubmitOperationResponse, cdk::Error> {
    let [melt_response, plan_response] = responses else {
        return Err(cdk::Error::Internal);
    };
    validate_bark_melt_submit_response(melt_response, melt_operation_id)?;
    if let Err(err) = plan_response.ensure_accepted() {
        tracing::debug!(
            quote = %quote_id,
            "Inline Bark melt plan was not accepted after melt applied; background observer will plan it: {}",
            err
        );
    }
    Ok(melt_response.clone())
}

/// Publish the wallet-authored melt and its deterministic Bark send plan in
/// one ordered Aleph unit. The existing rotating wallet publisher is retained:
/// non-primary members first wait for the identical melt operation to appear.
pub async fn submit_federated_bark_melt_with_plan(
    state: &dyn FederatedBarkNode,
    melt_envelope: FederationOperationEnvelope,
    quote_id: &QuoteId,
) -> Result<FederationSubmitOperationResponse, cdk::Error> {
    let federation = state
        .mint()
        .federation_config()
        .ok_or(cdk::Error::Internal)?;
    state.validate_envelope_admission(&melt_envelope).await?;
    let melt_operation_id = melt_envelope.operation_id()?;
    state.ensure_ready_for_public_submit().await?;
    if let Some(response) = state
        .wait_for_prior_wallet_publisher(melt_operation_id)
        .await?
    {
        validate_bark_melt_submit_response(&response, melt_operation_id)?;
        return Ok(response);
    }

    // If the melt operation is already in the local journal (for example on an
    // idempotent retry reaching the rank-0 publisher), reuse its consensus
    // outcome instead of building a second conflicting plan.
    if let Some(existing) = state
        .mint()
        .localstore()
        .get_federation_journal_entry(
            FederationJournalEntryKey::Operation(melt_operation_id),
            None,
        )
        .await?
    {
        let response = match existing.status() {
            FederationOperationStatus::Accepted => state.submit_envelope(melt_envelope).await?,
            _ => FederationSubmitOperationResponse::from_outcome(
                FederationJournalAppendOutcome::Duplicate(existing),
            ),
        };
        validate_bark_melt_submit_response(&response, melt_operation_id)?;
        return Ok(response);
    }

    let runtime = state.bark_runtime().ok_or(cdk::Error::Internal)?;
    let mut quote = state
        .mint()
        .localstore()
        .get_melt_quote(quote_id)
        .await?
        .ok_or(cdk::Error::UnknownQuote)?;
    quote.state = MeltQuoteState::Pending;
    let projection =
        super::projection::federation_bark_ready_indexed_projection(state.mint(), runtime)
            .await
            .map_err(super::projection::projection_error)?;
    let signer_set = federation_bark_signer_set_for_attempt(federation.public_config(), 1)?;
    let plan_envelope = match runtime.lightning_send_expiry_height().await {
        Ok(expires_at) => match runtime.propose_lightning_send(
            &quote,
            melt_operation_id,
            projection.snapshot(),
            crate::FederatedBarkSendProposal {
                actor: federation.member_id(),
                signer_set,
                attempt: 1,
                expires_at,
            },
        ) {
            Ok(plan) => Some(
                federation.operation_envelope(super::bark_federation_operation(
                    FederationBarkOperation::ActionPlan(plan),
                )?),
            ),
            Err(crate::Error::InsufficientAcceptedBalance) => {
                return Err(cdk::Error::Custom(
                    "federation Bark wallet has insufficient spendable balance for this melt"
                        .to_string(),
                ));
            }
            Err(err) => {
                tracing::debug!(
                    quote = %quote_id,
                    "Deferring inline Bark melt plan to background observer: {}",
                    err
                );
                None
            }
        },
        Err(err) => {
            tracing::debug!(
                quote = %quote_id,
                "Deferring inline Bark melt plan because expiry height is unavailable: {}",
                err
            );
            None
        }
    };
    let Some(plan_envelope) = plan_envelope else {
        let melt_response = state.submit_envelope(melt_envelope).await?;
        validate_bark_melt_submit_response(&melt_response, melt_operation_id)?;
        return Ok(melt_response);
    };

    let responses = match state
        .submit_ordered_successor_group(vec![melt_envelope.clone(), plan_envelope])
        .await
    {
        Ok(responses) => responses,
        Err(cdk::Error::Federation(FederationError::AlephBft(
            FederationAlephBftError::OrderedGroupInvalid { .. },
        ))) => {
            let melt_response = state.submit_envelope(melt_envelope).await?;
            validate_bark_melt_submit_response(&melt_response, melt_operation_id)?;
            return Ok(melt_response);
        }
        Err(err) => return Err(err),
    };
    handle_bark_melt_group_responses(quote_id, melt_operation_id, &responses)
}

async fn send_transition_entry(
    state: &dyn FederatedBarkNode,
    projection: &IndexedBarkProjection,
    action_id: cdk::federation::FederationBarkActionId,
    phase: FederationBarkSemanticPhase,
) -> Result<cdk::federation::FederationJournalEntry, cdk::Error> {
    let operation_id = projection
        .first_transition_for_phase(action_id, phase)
        .map(|record| record.operation_id)
        .ok_or(cdk::Error::Internal)?;
    state
        .mint()
        .localstore()
        .get_federation_journal_entry(FederationJournalEntryKey::Operation(operation_id), None)
        .await?
        .ok_or(cdk::Error::Internal)
}

async fn submit_bark_operation(
    state: &dyn FederatedBarkNode,
    envelope: cdk::federation::FederationOperationEnvelope,
) -> Result<FederationPaymentAdvancement, cdk::Error> {
    state.submit_envelope(envelope).await?.ensure_accepted()?;
    Ok(FederationPaymentAdvancement::Progressed)
}

#[cfg(test)]
mod tests {
    use cdk::federation::{
        FederationBarkActionId, FederationBarkDigest, FederationBarkMemberObservation,
        FederationBarkObservationRecord, FederationBarkObservationStatus, FederationBarkOperation,
        FederationBarkProjectionSnapshot, FederationOperationId, MemberId,
        FEDERATION_BARK_OPERATION_VERSION,
    };
    use cdk::Amount;

    use super::{matching_observer_count, send_needs_initiation, should_skip_initial_send_probe};
    use crate::IndexedBarkProjection;

    fn member(id: u16) -> MemberId {
        MemberId::new(id).expect("member ID")
    }

    fn observation(
        action_id: FederationBarkActionId,
        observer: MemberId,
        operation_index: u64,
        result_seed: u8,
    ) -> FederationBarkObservationRecord {
        FederationBarkObservationRecord {
            operation_id: FederationOperationId::from_bytes([operation_index as u8; 32]),
            operation_index,
            operation: FederationBarkOperation::MemberObservation(
                FederationBarkMemberObservation {
                    version: FEDERATION_BARK_OPERATION_VERSION,
                    action_id,
                    quote: Some("quote".to_string()),
                    observer,
                    observation_epoch: 1,
                    source_scope: FederationBarkDigest::from_bytes([3; 32]).expect("source scope"),
                    payment_hash: Some(
                        FederationBarkDigest::from_bytes([4; 32]).expect("payment hash"),
                    ),
                    status: FederationBarkObservationStatus::Failed,
                    amount: Amount::from(1_000),
                    fee: Amount::from(25),
                    result_hash: FederationBarkDigest::from_bytes([result_seed; 32])
                        .expect("result hash"),
                },
            ),
        }
    }

    #[test]
    fn outgoing_failure_quorum_requires_exact_matching_evidence() {
        let action_id = FederationBarkActionId::from_bytes([1; 32]).expect("action ID");
        let expected_result = FederationBarkDigest::from_bytes([9; 32]).expect("result hash");
        let mut projection = FederationBarkProjectionSnapshot {
            observations: vec![
                observation(action_id, member(1), 1, 9),
                observation(action_id, member(2), 2, 9),
                observation(action_id, member(3), 3, 8),
            ],
            ..FederationBarkProjectionSnapshot::default()
        };
        let indexed = IndexedBarkProjection::from_snapshot(projection.clone());

        assert_eq!(
            matching_observer_count(
                &indexed,
                action_id,
                FederationBarkObservationStatus::Failed,
                None,
            ),
            2,
        );
        assert_eq!(
            matching_observer_count(
                &indexed,
                action_id,
                FederationBarkObservationStatus::Failed,
                Some(expected_result),
            ),
            2,
        );

        projection
            .observations
            .push(observation(action_id, member(3), 4, 9));
        let indexed = IndexedBarkProjection::from_snapshot(projection);
        assert_eq!(
            matching_observer_count(
                &indexed,
                action_id,
                FederationBarkObservationStatus::Failed,
                Some(expected_result),
            ),
            3,
        );
    }

    #[test]
    fn only_a_typed_missing_status_authorizes_initiation() {
        assert!(!send_needs_initiation(
            &crate::FederatedBarkSendTerminalStatus::Pending,
        ));
        assert!(send_needs_initiation(
            &crate::FederatedBarkSendTerminalStatus::Missing,
        ));
    }

    #[test]
    fn attempt_zero_probe_skip_requires_freshly_cosigned_primary_actor_first_pass() {
        let actor = member(1);
        let peer = member(2);
        assert!(should_skip_initial_send_probe(0, actor, actor, 1, true));
        // Restart / already-consumed marker must still probe before initiating.
        assert!(!should_skip_initial_send_probe(0, actor, actor, 1, false));
        // Fallback rounds must probe first.
        assert!(!should_skip_initial_send_probe(1, actor, actor, 1, true));
        // Non-actor observers must probe first.
        assert!(!should_skip_initial_send_probe(0, actor, peer, 1, true));
        // Later observation epochs (retries) must probe first.
        assert!(!should_skip_initial_send_probe(0, actor, actor, 2, true));
    }

    #[test]
    fn handle_bark_melt_group_responses_survives_plan_rejection_and_preserves_melt_cashu_error() {
        use cdk::error::{ErrorCode, ErrorResponse};
        use cdk::federation::{
            FederationApplicationState, FederationId, FederationJournalAppendOutcome,
            FederationJournalDigest, FederationJournalEntry, FederationMeltOperation,
            FederationOperation, FederationOperationEnvelope, FederationSubmitOperationResponse,
        };
        use cdk::mint::QuoteId;
        use cdk::nuts::MeltRequest;

        use super::handle_bark_melt_group_responses;

        let quote_id = QuoteId::new();
        let envelope = FederationOperationEnvelope::new(
            FederationId::from_bytes([1; 32]),
            FederationOperation::Melt(FederationMeltOperation::new(MeltRequest::new(
                quote_id.to_string(),
                Vec::new(),
                None,
            ))),
        );
        let melt_op_id = envelope.operation_id().expect("melt op id");
        let make_response = |application: FederationApplicationState| {
            FederationSubmitOperationResponse::from_outcome(
                FederationJournalAppendOutcome::Appended(FederationJournalEntry {
                    index: 0,
                    operation_id: melt_op_id,
                    envelope: envelope.clone(),
                    conflict_keys: envelope.operation.conflict_keys(),
                    previous_order_digest: FederationJournalDigest::genesis(),
                    order_digest: FederationJournalDigest::from_bytes([2; 32]),
                    consensus_evidence: None,
                    application,
                }),
            )
        };

        // Case 1: Melt applied while inline plan lost a VTXO conflict race.
        let applied_melt = make_response(FederationApplicationState::Applied {});
        let conflicted_plan = make_response(FederationApplicationState::ConsensusRejected {});
        let accepted = handle_bark_melt_group_responses(
            &quote_id,
            melt_op_id,
            &[applied_melt, conflicted_plan.clone()],
        )
        .expect("applied melt must succeed even when inline plan is consensus-rejected");
        assert_eq!(accepted.outcome.entry().operation_id, melt_op_id);

        // Case 2: Melt rejected with Cashu TokenAlreadySpent preserves exact error.
        let rejected_melt = make_response(FederationApplicationState::Rejected {
            response: ErrorResponse::new(
                ErrorCode::TokenAlreadySpent,
                "Token already spent".to_string(),
            ),
        });
        let err = handle_bark_melt_group_responses(
            &quote_id,
            melt_op_id,
            &[rejected_melt, conflicted_plan],
        )
        .expect_err("rejected melt must return Cashu error");
        assert!(
            matches!(err, cdk::Error::TokenAlreadySpent),
            "expected TokenAlreadySpent, got: {err:?}"
        );
    }

    #[test]
    fn outgoing_evidence_delivery_wake_does_not_double_shift_standby_collector_round() {
        use super::super::evidence::bark_evidence_collector;
        use super::outgoing_evidence_collector_round;

        // 3-of-5 federation with actor Member 1 offline: standby collector is
        // Member 4 at collector_fallback_round = 3.
        let members = [member(1), member(2), member(3), member(4), member(5)];
        let actor = member(1);
        let required = 3u16;
        let delivered_round = 3u32;
        assert_eq!(
            bark_evidence_collector(members, actor, delivered_round),
            Some(member(4))
        );

        let effective_round =
            outgoing_evidence_collector_round(delivered_round, Some(delivered_round), required);
        assert_eq!(
            bark_evidence_collector(members, actor, effective_round),
            Some(member(4)),
            "standby collector Member 4 woken at round 3 must stay collector instead of shifting to Member 5"
        );
    }
}
