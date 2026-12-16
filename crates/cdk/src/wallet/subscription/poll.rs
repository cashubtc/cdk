//! The HTTP fallback, for a mint that serves no WebSocket.
//!
//! One pass asks the mint for the current state of every subscribed topic. It
//! is the less efficient path, so the bus only takes it while no stream is up.

use std::collections::BTreeMap;

use cdk_common::nut00::KnownMethod;
use cdk_common::nut17::NotificationId;
use cdk_common::pub_sub::{Error as PubsubError, LocalDelivery};
use cdk_common::{CheckStateRequest, PaymentMethod};

use super::bus::MintBus;
use super::{MintSubTopics, NotificationPayload};
use crate::event::MintEvent;

/// Ask the mint for the current state of everything subscribed, once.
///
/// Proof states go in one batched request, which is why the per-topic loop
/// below passes over them.
pub(super) async fn run(
    bus: &MintBus,
    topics: &BTreeMap<NotificationId<String>, u64>,
    delivery: &LocalDelivery<MintSubTopics>,
) -> Result<(), PubsubError> {
    let proofs = topics
        .keys()
        .filter_map(|topic| match topic {
            NotificationId::ProofState(p) => Some(*p),
            _ => None,
        })
        .collect::<Vec<_>>();

    if !proofs.is_empty() {
        for state in bus
            .connector
            .post_check_state(CheckStateRequest { ys: proofs })
            .await
            .map_err(|e| PubsubError::Internal(Box::new(e)))?
            .states
        {
            delivery.deliver(MintEvent::new(NotificationPayload::ProofState(state)));
        }
    }

    for topic in topics.keys().cloned() {
        match topic {
            NotificationId::ProofState(_) => {}
            NotificationId::MintQuoteBolt11(id) => {
                let response = match bus
                    .connector
                    .get_mint_quote_status(PaymentMethod::BOLT11, &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MintQuoteResponse::Bolt11(r) => r,
                        _ => {
                            tracing::error!("Unexpected response type for MintBolt11 {}", id);
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with MintBolt11 {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::MintQuoteBolt11Response(response),
                ));
            }
            NotificationId::MeltQuoteBolt11(id) => {
                let response = match bus
                    .connector
                    .get_melt_quote_status(PaymentMethod::BOLT11, &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MeltQuoteResponse::Bolt11(r) => r,
                        _ => {
                            tracing::error!("Unexpected response type for MeltBolt11 {}", id);
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with MeltBolt11 {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::MeltQuoteBolt11Response(response),
                ));
            }
            NotificationId::MintQuoteBolt12(id) => {
                let response = match bus
                    .connector
                    .get_mint_quote_status(PaymentMethod::BOLT12, &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MintQuoteResponse::Bolt12(r) => r,
                        _ => {
                            tracing::error!("Unexpected response type for MintBolt12 {}", id);
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with MintBolt12 {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::MintQuoteBolt12Response(response),
                ));
            }
            NotificationId::MeltQuoteBolt12(id) => {
                let response = match bus
                    .connector
                    .get_melt_quote_status(PaymentMethod::BOLT12, &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MeltQuoteResponse::Bolt12(r) => r,
                        _ => {
                            tracing::error!("Unexpected response type for MeltBolt12 {}", id);
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with MeltBolt12 {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::MeltQuoteBolt12Response(response),
                ));
            }
            NotificationId::MintQuoteOnchain(id) => {
                let response = match bus
                    .connector
                    .get_mint_quote_status(PaymentMethod::Known(KnownMethod::Onchain), &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MintQuoteResponse::Onchain(r) => r,
                        _ => {
                            tracing::error!("Unexpected response type for MintOnchain {}", id);
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with MintOnchain {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::MintQuoteOnchainResponse(response),
                ));
            }
            NotificationId::MeltQuoteOnchain(id) => {
                let response = match bus
                    .connector
                    .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Onchain), &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MeltQuoteResponse::Onchain(r) => r,
                        _ => {
                            tracing::error!("Unexpected response type for MeltOnchain {}", id);
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with MeltOnchain {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::MeltQuoteOnchainResponse(response),
                ));
            }
            NotificationId::MintQuoteCustom(method, id) => {
                let response = match bus
                    .connector
                    .get_mint_quote_status(PaymentMethod::Custom(method.clone()), &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MintQuoteResponse::Custom { response, .. } => response,
                        _ => {
                            tracing::error!(
                                "Unexpected response type for Custom Mint Quote {}",
                                id
                            );
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with Custom Mint Quote {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::CustomMintQuoteResponse(method, response),
                ));
            }
            NotificationId::MeltQuoteCustom(method, id) => {
                let response = match bus
                    .connector
                    .get_melt_quote_status(PaymentMethod::Custom(method.clone()), &id)
                    .await
                {
                    Ok(success) => match success {
                        cdk_common::MeltQuoteResponse::Custom((_, r)) => r,
                        _ => {
                            tracing::error!(
                                "Unexpected response type for Custom Melt Quote {}",
                                id
                            );
                            continue;
                        }
                    },
                    Err(err) => {
                        tracing::error!("Error with Custom Melt Quote {} with {:?}", id, err);
                        continue;
                    }
                };

                delivery.deliver(MintEvent::new(
                    NotificationPayload::CustomMeltQuoteResponse(method, response),
                ));
            }
        }
    }

    Ok(())
}
