//! Federation orchestration for public Cashu NUT-03/04/05 endpoints.

use cdk::federation::FederationMeltQuoteMetadata;
use cdk::mint::QuoteId;
use cdk::nuts::{MintResponse, PaymentMethod, SwapRequest, SwapResponse};
use cdk::{MeltQuoteCreateResponse, MeltQuoteResponse};

use crate::MintState;

pub(crate) const FEDERATION_MINT_PAYMENT_WAIT_FALLBACK_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(1);

#[cfg(any(feature = "federation-bark", feature = "federation-bdk"))]
type RouteFederationMintQuotePredecessor = cdk::federation::FederationOperationEnvelope;
#[cfg(not(any(feature = "federation-bark", feature = "federation-bdk")))]
type RouteFederationMintQuotePredecessor = ();

#[cfg(feature = "federation-bdk")]
fn ensure_local_onchain_wallet_present(
    state: &MintState,
    application_id: cdk::federation::FederationFrostApplicationId,
    application_key_epoch: u64,
) -> Result<(), cdk::Error> {
    let has_wallet = state
        .node
        .federation
        .onchain_wallets()
        .iter()
        .any(|wallet| {
            let wallet_scope = wallet.scope();
            wallet_scope.application_id() == application_id.to_bytes()
                && wallet_scope.application_key_epoch() == application_key_epoch
        });
    if !has_wallet {
        return Err(cdk::Error::Custom(
            "accepted federation address allocation has no local descriptor wallet".to_string(),
        ));
    }
    Ok(())
}

#[cfg(feature = "federation-bdk")]
fn derive_federation_onchain_address(
    runtime: &cdk::mint::FederationRuntimeConfig,
    application: &cdk::federation::FederationFrostApplicationConfig,
    keychain: cdk::federation::FederationAddressKeychain,
    derivation_index: u32,
) -> Result<String, cdk::Error> {
    let wallet = runtime
        .public_config()
        .frost_wallet
        .as_ref()
        .ok_or(cdk::Error::Internal)?;
    let script = wallet.derive_cdk_onchain_script(
        runtime.public_config(),
        application.application_id,
        application.application_key_epoch,
        keychain,
        derivation_index,
    )?;
    cdk_common::bitcoin::Address::from_script(script.as_script(), application.network)
        .map(|address| address.to_string())
        .map_err(|_| {
            cdk::Error::Federation(cdk::federation::FederationError::OperationStateInvalid {
                reason: "federated on-chain mint quote address is not representable",
            })
        })
}

#[cfg(feature = "federation-bdk")]
pub(crate) async fn prepare_federated_onchain_mint_quote_group(
    state: &MintState,
    request: cdk::mint::MintQuoteRequest,
) -> Result<
    (
        cdk::mint::MintQuoteResponse<QuoteId>,
        Option<cdk::cdk_payment::PaymentIdentifier>,
        Option<RouteFederationMintQuotePredecessor>,
    ),
    cdk::Error,
> {
    let quote_id = QuoteId::new();
    state.mint.check_mint_request_acceptable(&request).await?;
    let runtime = state.mint.federation_config().ok_or(cdk::Error::Internal)?;
    let application = runtime.cdk_onchain_application()?;
    ensure_local_onchain_wallet_present(
        state,
        application.application_id,
        application.application_key_epoch,
    )?;
    let allocation_scope = cdk::federation::FederationAddressAllocationScope {
        application_id: application.application_id,
        application_key_epoch: application.application_key_epoch,
    };
    let allocation_state = state.mint.federation_address_allocation_state().await?;
    let predicted_next_index = allocation_state
        .wallet(allocation_scope)
        .map_or(0, |wallet| wallet.external_next_index);
    if predicted_next_index > u64::from(cdk::federation::FEDERATION_MAX_DERIVATION_INDEX) {
        return Err(cdk::Error::Federation(
            cdk::federation::FederationError::AddressDerivationExhausted {
                keychain: cdk::federation::FederationAddressKeychain::External,
            },
        ));
    }
    let predicted_index = u32::try_from(predicted_next_index).map_err(|_| {
        cdk::Error::Federation(
            cdk::federation::FederationError::AddressDerivationExhausted {
                keychain: cdk::federation::FederationAddressKeychain::External,
            },
        )
    })?;
    let predicted_address = derive_federation_onchain_address(
        runtime,
        application,
        cdk::federation::FederationAddressKeychain::External,
        predicted_index,
    )?;
    let allocation_envelope = runtime.address_allocation_operation(
        quote_id.to_string(),
        application.application_id,
        application.application_key_epoch,
        cdk::federation::FederationAddressKeychain::External,
    )?;
    let (response, request_lookup_id) = state
        .mint
        .prepare_onchain_mint_quote(quote_id, request, predicted_address)
        .await?;
    Ok((response, Some(request_lookup_id), Some(allocation_envelope)))
}

#[cfg(feature = "federation-bdk")]
async fn onchain_mint_quote_address_raced(
    state: &MintState,
    runtime: &cdk::mint::FederationRuntimeConfig,
    response: &cdk::mint::MintQuoteResponse<QuoteId>,
) -> Result<bool, cdk::Error> {
    let application = runtime.cdk_onchain_application()?;
    let allocation_scope = cdk::federation::FederationAddressAllocationScope {
        application_id: application.application_id,
        application_key_epoch: application.application_key_epoch,
    };
    let Some(allocation) = state
        .mint
        .federation_address_allocation(allocation_scope, &response.quote().to_string())
        .await?
    else {
        return Ok(false);
    };
    if allocation.keychain != cdk::federation::FederationAddressKeychain::External {
        return Ok(false);
    }
    let actual_address = derive_federation_onchain_address(
        runtime,
        application,
        allocation.keychain,
        allocation.derivation_index,
    )?;
    if actual_address == response.request() {
        return Ok(false);
    }
    Ok(state
        .mint
        .localstore()
        .get_mint_quote(response.quote())
        .await?
        .is_none())
}

#[cfg(feature = "federation-bdk")]
async fn submit_fallback_federated_onchain_mint_quote(
    state: &MintState,
    runtime: &cdk::mint::FederationRuntimeConfig,
    request: cdk::mint::MintQuoteRequest,
) -> Result<cdk::mint::MintQuoteResponse<QuoteId>, cdk::Error> {
    let fallback_quote_id = QuoteId::new();
    let application = runtime.cdk_onchain_application()?;
    let address = state
        .node
        .allocate_federation_onchain_address(
            &fallback_quote_id.to_string(),
            application.application_id,
            application.application_key_epoch,
            cdk::federation::FederationAddressKeychain::External,
        )
        .await?;
    let (fallback_response, fallback_lookup_id) = state
        .mint
        .prepare_onchain_mint_quote(fallback_quote_id, request.clone(), address)
        .await?;
    let fallback_envelope = runtime.mint_quote_operation_with_lookup_id(
        fallback_response.quote().clone(),
        fallback_lookup_id,
        request,
        mint_quote_response_to_string(&fallback_response),
    );
    state
        .node
        .submit_federation_envelope(fallback_envelope)
        .await?;
    Ok(fallback_response)
}

pub(crate) async fn create_mint_quote(
    state: &MintState,
    request: cdk::mint::MintQuoteRequest,
) -> Result<Option<cdk::mint::MintQuoteResponse<QuoteId>>, cdk::Error> {
    if state.mint.federation_config().is_none() {
        return Ok(None);
    }

    let is_onchain = matches!(request, cdk::mint::MintQuoteRequest::Onchain(_));
    let (quote, request_lookup_id, ordered_predecessor) = {
        #[cfg(feature = "federation-bark")]
        if matches!(request, cdk::mint::MintQuoteRequest::Bolt11(_))
            && state.node.federation.bark_runtime().is_some()
        {
            let federation = state.mint.federation_config().ok_or(cdk::Error::Internal)?;
            let quote_id =
                cdk_federation::federated_bark_quote_id(federation.federation_id(), &request)?;
            state.mint.check_mint_request_acceptable(&request).await?;
            let (response, request_lookup_id, receive_prepared) =
                cdk_federation::prepare_federated_bark_mint_quote(
                    &state.node,
                    quote_id,
                    request.clone(),
                )
                .await?;
            (response, Some(request_lookup_id), receive_prepared)
        } else {
            #[cfg(feature = "federation-bdk")]
            if is_onchain {
                prepare_federated_onchain_mint_quote_group(state, request.clone()).await?
            } else {
                let (response, request_lookup_id) =
                    state.mint.prepare_mint_quote(request.clone()).await?;
                (response, Some(request_lookup_id), None)
            }
            #[cfg(not(feature = "federation-bdk"))]
            {
                let (response, request_lookup_id) =
                    state.mint.prepare_mint_quote(request.clone()).await?;
                (response, Some(request_lookup_id), None)
            }
        }
        #[cfg(not(feature = "federation-bark"))]
        {
            #[cfg(feature = "federation-bdk")]
            if is_onchain {
                prepare_federated_onchain_mint_quote_group(state, request.clone()).await?
            } else {
                let (response, request_lookup_id) =
                    state.mint.prepare_mint_quote(request.clone()).await?;
                (response, Some(request_lookup_id), None)
            }
            #[cfg(not(feature = "federation-bdk"))]
            {
                let (response, request_lookup_id) =
                    state.mint.prepare_mint_quote(request.clone()).await?;
                (response, Some(request_lookup_id), None)
            }
        }
    };

    if is_onchain {
        let quote = submit_federation_onchain_mint_quote_operation(
            state,
            request,
            quote,
            request_lookup_id,
            ordered_predecessor,
        )
        .await?;
        Ok(Some(quote))
    } else {
        submit_federation_mint_quote_operation(
            state,
            request,
            &quote,
            request_lookup_id,
            ordered_predecessor,
        )
        .await?;
        Ok(Some(quote))
    }
}

pub(crate) async fn check_mint_quotes(
    state: &MintState,
    quote_ids: &[QuoteId],
) -> Result<Option<Vec<cdk::mint::MintQuoteResponse<QuoteId>>>, cdk::Error> {
    if state.mint.federation_config().is_none() {
        return Ok(None);
    }

    Box::pin(
        state
            .node
            .federation
            .payment_observer
            .observe_mint_quotes(&state.node, quote_ids),
    )
    .await?;
    let mut responses = Vec::with_capacity(quote_ids.len());
    for quote_id in quote_ids {
        let quote = state
            .mint
            .localstore()
            .get_mint_quote(quote_id)
            .await?
            .ok_or(cdk::Error::UnknownQuote)?;
        responses.push(quote.try_into()?);
    }
    Ok(Some(responses))
}

pub(crate) async fn check_melt_quote(
    state: &MintState,
    quote_id: &QuoteId,
) -> Result<Option<MeltQuoteResponse<QuoteId>>, cdk::Error> {
    if state.mint.federation_config().is_none() {
        return Ok(None);
    }

    Box::pin(
        state
            .node
            .federation
            .payment_observer
            .observe_melt_quote(&state.node, quote_id),
    )
    .await?;
    federation_melt_response_from_store(state, quote_id)
        .await
        .map(Some)
}

pub(crate) async fn create_melt_quote(
    state: &MintState,
    request: cdk::MeltQuoteRequest,
) -> Result<Option<MeltQuoteCreateResponse<QuoteId>>, cdk::Error> {
    if state.mint.federation_config().is_none() {
        return Ok(None);
    }

    let (response, metadata) = state.mint.prepare_melt_quote(request.clone()).await?;
    submit_federation_melt_quote_operation(state, request, &response, Some(metadata)).await?;
    Ok(Some(response))
}

pub(crate) async fn process_federation_mint_input(
    state: &MintState,
    input: &cdk::mint::MintInput,
) -> Result<Option<MintResponse>, cdk::Error> {
    if state.mint.federation_config().is_none() {
        return Ok(None);
    }
    let correlation_id = input
        .quote_ids()
        .first()
        .map(ToString::to_string)
        .unwrap_or_else(|| "quote-less-mint".to_string());
    let timer = cdk::federation::latency::FederationLatencyTimer::start(
        cdk::federation::latency::FederationLatencyCorrelation::Quote,
        correlation_id,
        cdk::federation::latency::FederationLatencyBackend::CASHU,
        cdk::federation::latency::FederationLatencyDirection::Incoming,
        cdk::federation::latency::FederationLatencyPhase::CASHU_MINT,
    );
    let result = async {
        state
            .node
            .ensure_federation_ready_for_public_submit()
            .await?;
        ensure_federation_mint_quotes_paid_for_signing(state, input).await?;

        let Some(operation_id) = submit_federation_mint_operation(state, input.clone()).await?
        else {
            return Ok(None);
        };

        Ok(Some(
            state
                .mint
                .persisted_mint_share_response(operation_id, input)
                .await?,
        ))
    }
    .await;
    timer.finish(cdk::federation::latency::FederationLatencyOutcome::from_success(result.is_ok()));
    result
}

async fn ensure_federation_mint_quotes_paid_for_signing(
    state: &MintState,
    input: &cdk::mint::MintInput,
) -> Result<(), cdk::Error> {
    if state.mint.federation_config().is_none() {
        return Ok(());
    }

    let quote_ids = input.quote_ids();
    if quote_ids.is_empty() {
        return Ok(());
    }

    let timer = cdk::federation::latency::FederationLatencyTimer::start(
        cdk::federation::latency::FederationLatencyCorrelation::Quote,
        quote_ids
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "quote-less-mint".to_string()),
        cdk::federation::latency::FederationLatencyBackend::CASHU,
        cdk::federation::latency::FederationLatencyDirection::Incoming,
        cdk::federation::latency::FederationLatencyPhase::MINT_PAYMENT_WAIT,
    );
    let result = async {
        Box::pin(
            state
                .node
                .federation
                .payment_observer
                .observe_mint_quotes(&state.node, &quote_ids),
        )
        .await?;

        let wait_timeout = state
            .node
            .federation
            .peer_sync_config()
            .unwrap_or_default()
            .operation_submission_timeout;
        tokio::time::timeout(
            wait_timeout,
            wait_for_federation_mint_quotes_paid_locally(state, &quote_ids),
        )
        .await
        .map_err(|_| cdk::Error::PendingQuote)?
    }
    .await;
    let outcome = match &result {
        Ok(()) => cdk::federation::latency::FederationLatencyOutcome::Success,
        Err(cdk::Error::PendingQuote) => {
            cdk::federation::latency::FederationLatencyOutcome::Timeout
        }
        Err(_) => cdk::federation::latency::FederationLatencyOutcome::Error,
    };
    timer.finish(outcome);
    result
}

struct FederationMintQuoteWaitSubscription {
    id: std::sync::Arc<cdk::subscription::SubId>,
    topics: Vec<cdk::nuts::nut17::NotificationId<QuoteId>>,
}

impl cdk_common::pub_sub::SubscriptionRequest for FederationMintQuoteWaitSubscription {
    type Topic = cdk::nuts::nut17::NotificationId<QuoteId>;
    type SubscriptionId = cdk::subscription::SubId;

    fn try_get_topics(&self) -> Result<Vec<Self::Topic>, cdk_common::pub_sub::Error> {
        Ok(self.topics.clone())
    }

    fn subscription_name(&self) -> std::sync::Arc<Self::SubscriptionId> {
        std::sync::Arc::clone(&self.id)
    }
}

fn mint_quote_notification_topic(
    quote: &cdk::mint::MintQuote,
) -> cdk::nuts::nut17::NotificationId<QuoteId> {
    match &quote.payment_method {
        PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt11) => {
            cdk::nuts::nut17::NotificationId::MintQuoteBolt11(quote.id.clone())
        }
        PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Bolt12) => {
            cdk::nuts::nut17::NotificationId::MintQuoteBolt12(quote.id.clone())
        }
        PaymentMethod::Known(cdk::nuts::nut00::KnownMethod::Onchain) => {
            cdk::nuts::nut17::NotificationId::MintQuoteOnchain(quote.id.clone())
        }
        PaymentMethod::Custom(method) => {
            cdk::nuts::nut17::NotificationId::MintQuoteCustom(method.clone(), quote.id.clone())
        }
    }
}

fn mint_event_may_be_paid(event: &cdk::event::MintEvent<QuoteId>) -> bool {
    match event.inner() {
        cdk::nuts::nut17::NotificationPayload::MintQuoteBolt11Response(response) => matches!(
            response.state,
            cdk::nuts::MintQuoteState::Paid | cdk::nuts::MintQuoteState::Issued
        ),
        cdk::nuts::nut17::NotificationPayload::MintQuoteBolt12Response(response) => {
            response.amount_paid > cdk::Amount::ZERO || response.amount_issued > cdk::Amount::ZERO
        }
        cdk::nuts::nut17::NotificationPayload::MintQuoteOnchainResponse(response) => {
            response.amount_paid > cdk::Amount::ZERO || response.amount_issued > cdk::Amount::ZERO
        }
        cdk::nuts::nut17::NotificationPayload::CustomMintQuoteResponse(_, response) => {
            response.amount_paid > cdk::Amount::ZERO || response.amount_issued > cdk::Amount::ZERO
        }
        _ => false,
    }
}

async fn federation_mint_quotes_are_paid_locally(
    state: &MintState,
    quote_ids: &[QuoteId],
) -> Result<bool, cdk::Error> {
    for quote_id in quote_ids {
        let quote = state
            .mint
            .localstore()
            .get_mint_quote(quote_id)
            .await?
            .ok_or(cdk::Error::UnknownQuote)?;
        if !matches!(
            quote.state(),
            cdk::nuts::MintQuoteState::Paid | cdk::nuts::MintQuoteState::Issued
        ) {
            return Ok(false);
        }
    }

    Ok(true)
}

pub(crate) async fn wait_for_federation_mint_quotes_paid_locally(
    state: &MintState,
    quote_ids: &[QuoteId],
) -> Result<(), cdk::Error> {
    wait_for_federation_mint_quotes_paid_locally_with_fallback(
        state,
        quote_ids,
        FEDERATION_MINT_PAYMENT_WAIT_FALLBACK_INTERVAL,
    )
    .await
}

pub(crate) async fn wait_for_federation_mint_quotes_paid_locally_with_fallback(
    state: &MintState,
    quote_ids: &[QuoteId],
    fallback_interval: std::time::Duration,
) -> Result<(), cdk::Error> {
    let mut all_paid = true;
    let mut topics = Vec::with_capacity(quote_ids.len());
    for quote_id in quote_ids {
        let quote = state
            .mint
            .localstore()
            .get_mint_quote(quote_id)
            .await?
            .ok_or(cdk::Error::UnknownQuote)?;
        if !matches!(
            quote.state(),
            cdk::nuts::MintQuoteState::Paid | cdk::nuts::MintQuoteState::Issued
        ) {
            all_paid = false;
        }
        topics.push(mint_quote_notification_topic(&quote));
    }

    if all_paid {
        return Ok(());
    }

    // Subscribe to both quote-payment pubsub events and the finalized journal
    // frontier BEFORE re-checking SQLite so concurrent updates cannot be missed.
    let mut applied_frontier = state.node.federation.subscribe_applied_frontier();
    let mut pubsub_sub = match state.mint.pubsub_manager().subscribe(
        FederationMintQuoteWaitSubscription {
            id: std::sync::Arc::new(cdk::subscription::SubId::from(format!(
                "fed-mint-wait-{}",
                uuid::Uuid::new_v4()
            ))),
            topics,
        },
    ) {
        Ok(sub) => Some(sub),
        Err(err) => {
            tracing::warn!(
                    "Failed to subscribe to local mint quote notifications; falling back to frontier/timer wait: {}",
                    err
                );
            None
        }
    };
    let mut pubsub_closed = pubsub_sub.is_none();
    let mut frontier_closed = applied_frontier.is_none();

    loop {
        if let Some(frontier) = applied_frontier.as_mut() {
            if !frontier_closed {
                let _ = *frontier.borrow_and_update();
            }
        }

        if federation_mint_quotes_are_paid_locally(state, quote_ids).await? {
            return Ok(());
        }

        let fallback = tokio::time::sleep(fallback_interval);
        tokio::pin!(fallback);

        loop {
            tokio::select! {
                event = async {
                    match pubsub_sub.as_mut() {
                        Some(sub) => sub.recv().await,
                        None => std::future::pending().await,
                    }
                }, if !pubsub_closed => {
                    match event {
                        Some(event) => {
                            if mint_event_may_be_paid(&event) {
                                break;
                            }
                        }
                        None => {
                            pubsub_closed = true;
                        }
                    }
                }
                changed = async {
                    match applied_frontier.as_mut() {
                        Some(frontier) => frontier.changed().await,
                        None => std::future::pending().await,
                    }
                }, if !frontier_closed => {
                    match changed {
                        Ok(()) => break,
                        Err(_) => {
                            frontier_closed = true;
                        }
                    }
                }
                () = &mut fallback => {
                    break;
                }
            }
        }
    }
}

async fn observe_federation_mint_quote_immediately(state: &MintState, quote_id: &QuoteId) {
    match Box::pin(
        state
            .node
            .federation
            .payment_observer
            .observe_mint_quotes(&state.node, std::slice::from_ref(quote_id)),
    )
    .await
    {
        Ok(submitted) if submitted > 0 => {
            tracing::debug!(
                quote = %quote_id,
                "Submitted immediate federation mint payment observation"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::debug!(
                quote = %quote_id,
                "Immediate federation mint payment observation failed: {}",
                err
            );
        }
    }
}

async fn submit_federation_mint_quote_operation(
    state: &MintState,
    request: cdk::mint::MintQuoteRequest,
    response: &cdk::mint::MintQuoteResponse<QuoteId>,
    request_lookup_id: Option<cdk::cdk_payment::PaymentIdentifier>,
    ordered_predecessor: Option<RouteFederationMintQuotePredecessor>,
) -> Result<(), cdk::Error> {
    let Some(config) = state.mint.federation_config() else {
        return Ok(());
    };
    if ordered_predecessor.is_none()
        && state
            .mint
            .localstore()
            .get_mint_quote(response.quote())
            .await?
            .is_some()
    {
        observe_federation_mint_quote_immediately(state, response.quote()).await;
        return Ok(());
    }
    let request_lookup_id = request_lookup_id.ok_or(cdk::Error::Internal)?;
    let envelope = config.mint_quote_operation_with_lookup_id(
        response.quote().clone(),
        request_lookup_id,
        request,
        mint_quote_response_to_string(response),
    );
    #[cfg(any(feature = "federation-bark", feature = "federation-bdk"))]
    match ordered_predecessor {
        Some(predecessor) => {
            let responses = state
                .node
                .submit_federation_ordered_successor_group(vec![predecessor, envelope])
                .await?;
            let [predecessor_response, quote_response] = responses.as_slice() else {
                return Err(cdk::Error::Internal);
            };
            predecessor_response.ensure_accepted()?;
            quote_response.ensure_accepted()?;
        }
        None => {
            state.node.submit_federation_envelope(envelope).await?;
        }
    }
    #[cfg(not(any(feature = "federation-bark", feature = "federation-bdk")))]
    {
        let _ = ordered_predecessor;
        state.node.submit_federation_envelope(envelope).await?;
    }
    observe_federation_mint_quote_immediately(state, response.quote()).await;
    Ok(())
}

pub(crate) async fn submit_federation_onchain_mint_quote_operation(
    state: &MintState,
    request: cdk::mint::MintQuoteRequest,
    response: cdk::mint::MintQuoteResponse<QuoteId>,
    request_lookup_id: Option<cdk::cdk_payment::PaymentIdentifier>,
    ordered_predecessor: Option<RouteFederationMintQuotePredecessor>,
) -> Result<cdk::mint::MintQuoteResponse<QuoteId>, cdk::Error> {
    #[cfg(feature = "federation-bdk")]
    let has_predecessor = ordered_predecessor.is_some();
    #[cfg(feature = "federation-bdk")]
    let fallback_request = request.clone();
    match submit_federation_mint_quote_operation(
        state,
        request,
        &response,
        request_lookup_id,
        ordered_predecessor,
    )
    .await
    {
        Ok(()) => {
            #[cfg(feature = "federation-bdk")]
            if has_predecessor {
                if let Some(config) = state.mint.federation_config() {
                    let application = config.cdk_onchain_application()?;
                    state
                        .node
                        .reveal_accepted_federation_onchain_address(
                            &response.quote().to_string(),
                            application.application_id,
                            application.application_key_epoch,
                            cdk::federation::FederationAddressKeychain::External,
                        )
                        .await?
                        .ok_or_else(|| {
                            cdk::Error::Custom(
                                "accepted federation address allocation is not materialized"
                                    .to_string(),
                            )
                        })?;
                }
            }
            Ok(response)
        }
        Err(err) => {
            #[cfg(feature = "federation-bdk")]
            if has_predecessor {
                if let Some(config) = state.mint.federation_config() {
                    if onchain_mint_quote_address_raced(state, config, &response).await? {
                        tracing::debug!(
                            quote = %response.quote(),
                            "Speculative on-chain mint quote address raced with concurrent allocation; falling back to two-round allocation"
                        );
                        let fallback_response = submit_fallback_federated_onchain_mint_quote(
                            state,
                            config,
                            fallback_request,
                        )
                        .await?;
                        observe_federation_mint_quote_immediately(state, fallback_response.quote())
                            .await;
                        return Ok(fallback_response);
                    }
                }
            }
            Err(err)
        }
    }
}

async fn submit_federation_melt_quote_operation(
    state: &MintState,
    request: cdk::MeltQuoteRequest,
    response: &MeltQuoteCreateResponse<QuoteId>,
    metadata: Option<FederationMeltQuoteMetadata>,
) -> Result<(), cdk::Error> {
    let Some(config) = state.mint.federation_config() else {
        return Ok(());
    };
    let quote = response.quote().cloned().ok_or(cdk::Error::UnknownQuote)?;
    let metadata = metadata.ok_or(cdk::Error::Internal)?;
    let envelope = config.melt_quote_operation(quote, request, response.clone(), metadata);
    state.node.submit_federation_envelope(envelope).await?;
    Ok(())
}

pub(crate) async fn submit_federation_mint_operation(
    state: &MintState,
    input: cdk::mint::MintInput,
) -> Result<Option<cdk::federation::FederationOperationId>, cdk::Error> {
    let Some(config) = state.mint.effective_federation_config().await? else {
        return Ok(None);
    };
    let envelope = config.mint_operation(input)?;
    let response = state.node.submit_federation_envelope(envelope).await?;
    Ok(Some(response.operation_id))
}

pub(crate) fn mint_quote_response_to_string(
    response: &cdk::mint::MintQuoteResponse<QuoteId>,
) -> cdk::mint::MintQuoteResponse<String> {
    match response {
        cdk::mint::MintQuoteResponse::Bolt11(response) => {
            cdk::mint::MintQuoteResponse::Bolt11(response.to_string_id())
        }
        cdk::mint::MintQuoteResponse::Bolt12(response) => {
            cdk::mint::MintQuoteResponse::Bolt12(response.to_string_id())
        }
        cdk::mint::MintQuoteResponse::Onchain(response) => {
            cdk::mint::MintQuoteResponse::Onchain(response.to_string_id())
        }
        cdk::mint::MintQuoteResponse::Custom { method, response } => {
            cdk::mint::MintQuoteResponse::Custom {
                method: method.clone(),
                response: response.to_string_id(),
            }
        }
    }
}

pub(crate) async fn process_federation_melt_request(
    state: &MintState,
    payload: &cdk::nuts::MeltRequest<QuoteId>,
) -> Result<Option<MeltQuoteResponse<QuoteId>>, cdk::Error> {
    let Some(config) = state.mint.effective_federation_config().await? else {
        return Ok(None);
    };
    let envelope =
        if cdk_common::SpendingConditionVerification::verify_spending_conditions_at(payload, 0)
            .is_ok()
        {
            config.melt_operation_async(payload.clone()).await?
        } else {
            let attestations = state.node.collect_federation_time_attestations().await?;
            config
                .melt_operation_with_time_attestations_async(payload.clone(), attestations)
                .await?
        };
    let timer = cdk::federation::latency::FederationLatencyTimer::start(
        cdk::federation::latency::FederationLatencyCorrelation::Quote,
        payload.quote().to_string(),
        cdk::federation::latency::FederationLatencyBackend::CASHU,
        cdk::federation::latency::FederationLatencyDirection::Outgoing,
        cdk::federation::latency::FederationLatencyPhase::CASHU_MELT,
    );
    let result = async {
        #[cfg(feature = "federation-bark")]
        let submitted_bark_group = {
            let quote = state
                .mint
                .localstore()
                .get_melt_quote(payload.quote())
                .await?
                .ok_or(cdk::Error::UnknownQuote)?;
            if state.node.federation.bark_runtime().is_some()
                && matches!(
                    quote.request,
                    cdk_common::mint::MeltPaymentRequest::Bolt11 { .. }
                )
            {
                cdk_federation::submit_federated_bark_melt_with_plan(
                    &state.node,
                    envelope.clone(),
                    payload.quote(),
                )
                .await?;
                true
            } else {
                false
            }
        };
        #[cfg(not(feature = "federation-bark"))]
        let submitted_bark_group = false;
        if !submitted_bark_group {
            state.node.submit_federation_envelope(envelope).await?;
        }
        if let Err(err) = Box::pin(
            state
                .node
                .federation
                .payment_observer
                .observe_melt_quote(&state.node, payload.quote()),
        )
        .await
        {
            tracing::debug!(
                quote = %payload.quote(),
                "Immediate federation melt payment observation deferred: {}",
                err
            );
        }
        if federation_melt_quote_is_failed_terminal(state, payload.quote()).await? {
            return Err(cdk::Error::PaymentFailed);
        }

        Ok(Some(
            federation_melt_response_from_store(state, payload.quote()).await?,
        ))
    }
    .await;
    timer.finish(cdk::federation::latency::FederationLatencyOutcome::from_success(result.is_ok()));
    result
}

pub(crate) async fn federation_melt_response_from_store(
    state: &MintState,
    quote_id: &QuoteId,
) -> Result<MeltQuoteResponse<QuoteId>, cdk::Error> {
    let quote = state
        .mint
        .localstore()
        .get_melt_quote(quote_id)
        .await?
        .ok_or(cdk::Error::UnknownQuote)?;
    let change = state
        .mint
        .localstore()
        .get_blind_signatures_for_quote(quote_id)
        .await?;
    let change_opt = if change.is_empty() {
        None
    } else {
        Some(change)
    };

    Ok(quote.into_response(change_opt))
}

pub(crate) async fn federation_melt_quote_is_failed_terminal(
    state: &MintState,
    quote_id: &QuoteId,
) -> Result<bool, cdk::Error> {
    let Some(quote) = state.mint.localstore().get_melt_quote(quote_id).await? else {
        return Ok(false);
    };
    if !matches!(
        quote.state,
        cdk::nuts::MeltQuoteState::Unpaid | cdk::nuts::MeltQuoteState::Failed
    ) {
        return Ok(false);
    }
    let saga = state
        .mint
        .localstore()
        .get_melt_saga_by_quote_id(quote_id)
        .await?;

    Ok(saga.is_none())
}

pub(crate) async fn process_federation_swap(
    state: &MintState,
    payload: &SwapRequest,
) -> Result<Option<SwapResponse>, cdk::Error> {
    let Some(config) = state.mint.effective_federation_config().await? else {
        return Ok(None);
    };
    let envelope =
        if cdk_common::SpendingConditionVerification::verify_spending_conditions_at(payload, 0)
            .is_ok()
        {
            config.swap_operation_async(payload.clone()).await?
        } else {
            let attestations = state.node.collect_federation_time_attestations().await?;
            config
                .swap_operation_with_time_attestations_async(payload.clone(), attestations)
                .await?
        };
    let operation_id = envelope.operation_id()?;
    let timer = cdk::federation::latency::FederationLatencyTimer::start(
        cdk::federation::latency::FederationLatencyCorrelation::Operation,
        operation_id.to_string(),
        cdk::federation::latency::FederationLatencyBackend::CASHU,
        cdk::federation::latency::FederationLatencyDirection::Internal,
        cdk::federation::latency::FederationLatencyPhase::CASHU_SWAP,
    );
    let result = async {
        let response = state.node.submit_federation_envelope(envelope).await?;
        state
            .mint
            .persisted_swap_share_response(response.operation_id, payload)
            .await
    }
    .await;
    timer.finish(cdk::federation::latency::FederationLatencyOutcome::from_success(result.is_ok()));
    result.map(Some)
}
