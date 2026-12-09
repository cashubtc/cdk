use cdk::subscription::Params;
use cdk::ws::WsResponseResult;
use cdk_common::pub_sub::Error as PubSubError;
use cdk_common::terminal::escape_control;

use super::{WsContext, WsError, MAX_FILTERS_PER_SUBSCRIPTION, MAX_SUBSCRIPTIONS_PER_CONNECTION};

/// The `handle` method is called when a client sends a subscription request
pub(crate) async fn handle(
    context: &mut WsContext,
    params: Params,
) -> Result<WsResponseResult, WsError> {
    let sub_id = params.id.clone();
    if context.subscriptions.contains_key(&sub_id) {
        // Subscription ID already exits. Returns an error instead of
        // replacing the other subscription or avoiding it.
        return Err(WsError::InvalidParams);
    }

    if context.subscriptions.len() >= MAX_SUBSCRIPTIONS_PER_CONNECTION {
        tracing::warn!(
            "WebSocket subscription request exceeds per-connection limit: {} >= {}",
            context.subscriptions.len(),
            MAX_SUBSCRIPTIONS_PER_CONNECTION
        );
        return Err(WsError::InvalidParams);
    }

    let max_filters = MAX_FILTERS_PER_SUBSCRIPTION;
    if params.filters.len() > max_filters {
        tracing::warn!(
            "WebSocket subscription request exceeds max filters limit: {} > {}",
            params.filters.len(),
            max_filters
        );
        return Err(WsError::InvalidParams);
    }

    let mut subscription = context
        .state
        .mint
        .pubsub_manager()
        .subscribe(params)
        .map_err(|err| match err {
            PubSubError::ParsingError(reason) => {
                tracing::warn!(
                    "Invalid WebSocket subscription params: {}",
                    escape_control(&reason)
                );
                WsError::InvalidParams
            }
            other => {
                tracing::error!("Could not subscribe: {other}");
                WsError::InternalError
            }
        })?;

    let publisher = context.publisher.clone();
    let sub_id_for_sender = sub_id.clone();
    let mut flush = context.flush.subscribe();
    context.subscriptions.insert(
        sub_id.clone(),
        tokio::spawn(async move {
            // Set once the connection is closing. The forwarder then hands
            // over what the subscription already holds, so the client is
            // still told, and ends.
            let mut flushing = false;
            loop {
                let response = match flushing {
                    false => tokio::select! {
                        biased;
                        response = subscription.recv() => response,
                        _ = async { let _ = flush.wait_for(|flush| *flush).await; } => {
                            flushing = true;
                            continue;
                        }
                    },
                    true => subscription.try_recv(),
                };
                let Some(response) = response else {
                    break;
                };
                let notification = (sub_id_for_sender.clone(), response.into_inner());
                // The signal is read again here: a notification taken just
                // before the forwarder saw it is owed to the client as well.
                match flushing || *flush.borrow() {
                    // A client that does not keep up loses notifications
                    // rather than have them held for it: waiting here would
                    // keep the subscription's own queue filled for as long
                    // as the client stays slow.
                    false => {
                        let _ = publisher.try_send(notification);
                    }
                    // A closing connection keeps taking for a limited time,
                    // and aborts this task if the client does not keep up,
                    // so the wait for room is bounded.
                    true => {
                        if publisher.send(notification).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }),
    );
    Ok(WsResponseResult {
        status: "OK".to_string(),
        sub_id,
    })
}
