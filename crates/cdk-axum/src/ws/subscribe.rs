use cdk::subscription::Params;
use cdk::ws::WsResponseResult;
use cdk_common::pub_sub::Error as PubSubError;
use cdk_common::terminal::escape_control;
use tokio::task::JoinHandle;

use super::{Subscription, WsContext, WsError};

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

    let limits = *context.state.ws_limits();

    if context.subscriptions.len() >= limits.max_subscriptions_per_connection {
        tracing::warn!(
            "WebSocket subscription request exceeds per-connection limit: {} >= {}",
            context.subscriptions.len(),
            limits.max_subscriptions_per_connection
        );
        return Err(WsError::ServerBusy);
    }

    let max_filters = limits.max_filters_per_subscription;
    if params.filters.len() > max_filters {
        tracing::warn!(
            "WebSocket subscription request exceeds max filters limit: {} > {}",
            params.filters.len(),
            max_filters
        );
        return Err(WsError::InvalidParams);
    }

    let forwarder = forward(context, params.clone())?;
    context
        .subscriptions
        .insert(sub_id.clone(), Subscription { params, forwarder });
    Ok(WsResponseResult {
        status: "OK".to_string(),
        sub_id,
    })
}

/// Subscribe again to everything the connection is subscribed to
///
/// A new subscription starts with the current state from the database, so the
/// client is told what it may have missed.
pub(super) async fn refresh(context: &mut WsContext) -> Result<(), WsError> {
    let sub_ids: Vec<_> = context.subscriptions.keys().cloned().collect();
    for sub_id in sub_ids {
        // As in `unsubscribe`, the old forwarder stays with the context until
        // it has ended. What it still holds is covered by the current state.
        if let Some(subscription) = context.subscriptions.get_mut(&sub_id) {
            subscription.forwarder.abort();
            let _ = (&mut subscription.forwarder).await;
        }
        let Some(Subscription { params, .. }) = context.subscriptions.remove(&sub_id) else {
            continue;
        };
        let forwarder = forward(context, params.clone())?;
        context
            .subscriptions
            .insert(sub_id, Subscription { params, forwarder });
    }
    Ok(())
}

/// Subscribe to `params` and start handing its notifications to the connection
fn forward(context: &WsContext, params: Params) -> Result<JoinHandle<()>, WsError> {
    let sub_id = params.id.clone();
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
    let mut flush = context.flush.subscribe();
    Ok(tokio::spawn(async move {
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
            let notification = (sub_id.clone(), response.into_inner());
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
    }))
}
