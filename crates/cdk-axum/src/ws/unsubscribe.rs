use cdk::ws::{WsResponseResult, WsUnsubscribeRequest};

use super::{WsContext, WsError};

pub(crate) async fn handle(
    context: &mut WsContext,
    req: WsUnsubscribeRequest,
) -> Result<WsResponseResult, WsError> {
    let Some(subscription) = context.subscriptions.get_mut(&req.sub_id) else {
        return Err(WsError::InvalidParams);
    };
    // The forwarder stays with the context until it has ended. A stopping
    // mint can interrupt this wait, and the connection then still has the
    // forwarder to wait for before it lets go of the mint.
    subscription.forwarder.abort();
    let _ = (&mut subscription.forwarder).await;
    context.subscriptions.remove(&req.sub_id);
    Ok(WsResponseResult {
        status: "OK".to_string(),
        sub_id: req.sub_id,
    })
}
