//! WASM WebSocket implementation using web-sys + wasm-bindgen

use std::cell::RefCell;
use std::rc::Rc;

use futures::StreamExt;
use futures_channel::{mpsc, oneshot};
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, CloseEvent, ErrorEvent, MessageEvent, WebSocket};

use super::WsError;

/// Both `onopen` and `onerror` finish the handshake, so whichever fires first
/// takes the sender and the other finds it gone.
type OpenSignal = Rc<RefCell<Option<oneshot::Sender<Result<(), WsError>>>>>;

/// Keeps the socket and its four closures together, because a closure that the
/// browser still points at throws an uncaught exception once it is freed. The
/// handshake holds one of these, so a caller who cancels `connect` mid-connect
/// clears the handlers instead of leaving the browser with freed closures.
struct Socket {
    ws: WebSocket,
    _onopen: Closure<dyn FnMut(JsValue)>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onerror: Closure<dyn FnMut(ErrorEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
}

impl Drop for Socket {
    /// The close is best effort: the handlers are gone by then, so a browser
    /// that refuses the call can no longer reach a freed closure.
    fn drop(&mut self) {
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onerror(None);
        self.ws.set_onclose(None);

        if let Err(e) = self.ws.close() {
            tracing::debug!("closing the WebSocket on drop failed: {:?}", e);
        }
    }
}

/// WebSocket sender half
pub struct WsSender {
    socket: Rc<Socket>,
}

impl std::fmt::Debug for WsSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsSender").finish_non_exhaustive()
    }
}

/// WebSocket receiver half
pub struct WsReceiver {
    rx: mpsc::UnboundedReceiver<Result<String, WsError>>,
    _socket: Rc<Socket>,
}

impl std::fmt::Debug for WsReceiver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsReceiver").finish_non_exhaustive()
    }
}

impl WsSender {
    /// Send a text message over the WebSocket
    pub async fn send(&mut self, text: String) -> Result<(), WsError> {
        self.socket
            .ws
            .send_with_str(&text)
            .map_err(|e| WsError::Transient(format!("{:?}", e)))
    }

    /// Send a close frame
    pub async fn close(&mut self) -> Result<(), WsError> {
        self.socket
            .ws
            .close()
            .map_err(|e| WsError::Transient(format!("{:?}", e)))
    }
}

impl WsReceiver {
    /// Receive the next text message. Returns `None` when the connection is closed.
    pub async fn recv(&mut self) -> Option<Result<String, WsError>> {
        self.rx.next().await
    }
}

/// Connect to a WebSocket endpoint.
///
/// On WASM, custom headers are not supported by the browser WebSocket API.
/// If `headers` is non-empty, a warning is logged and headers are ignored.
pub async fn connect(
    url: &str,
    headers: &[(&str, &str)],
) -> Result<(WsSender, WsReceiver), WsError> {
    if !headers.is_empty() {
        tracing::warn!(
            "WebSocket headers are not supported on WASM (browser limitation). \
             {} header(s) will be ignored.",
            headers.len()
        );
    }

    let ws = WebSocket::new(url).map_err(|e| WsError::Terminal(format!("{:?}", e)))?;
    ws.set_binary_type(BinaryType::Arraybuffer);

    handshake(ws).await
}

/// Takes the socket instead of a URL, so a test can keep a second handle to it
/// and read back what a cancelled or rejected handshake left installed.
async fn handshake(ws: WebSocket) -> Result<(WsSender, WsReceiver), WsError> {
    let (msg_tx, msg_rx) = mpsc::unbounded::<Result<String, WsError>>();
    let (open_tx, open_rx) = oneshot::channel::<Result<(), WsError>>();

    let open_tx: OpenSignal = Rc::new(RefCell::new(Some(open_tx)));

    let open_tx_open = Rc::clone(&open_tx);
    let onopen = Closure::<dyn FnMut(JsValue)>::new(move |_: JsValue| {
        if let Some(tx) = open_tx_open.borrow_mut().take() {
            let _ = tx.send(Ok(()));
        }
    });
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));

    let msg_tx_msg: mpsc::UnboundedSender<Result<String, WsError>> = msg_tx.clone();
    let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
        if let Some(text) = e.data().as_string() {
            let _ = msg_tx_msg.unbounded_send(Ok(text));
        }
    });
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));

    let open_tx_err = Rc::clone(&open_tx);
    let msg_tx_err: mpsc::UnboundedSender<Result<String, WsError>> = msg_tx.clone();
    let onerror = Closure::<dyn FnMut(ErrorEvent)>::new(move |_e: ErrorEvent| {
        if let Some(tx) = open_tx_err.borrow_mut().take() {
            // Browsers do not expose the HTTP status or handshake failure
            // reason. Treat an initial failure as unsupported so a permanent
            // 404 or authentication rejection falls back to polling instead
            // of reconnecting forever.
            let _ = tx.send(Err(WsError::NotSupported(
                "the browser rejected the WebSocket connection".to_string(),
            )));
        } else {
            let _ = msg_tx_err.unbounded_send(Err(WsError::Transient(
                "WebSocket connection failed".to_string(),
            )));
        }
    });
    ws.set_onerror(Some(onerror.as_ref().unchecked_ref()));

    let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |_e: CloseEvent| {
        msg_tx.close_channel();
    });
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));

    let socket = Rc::new(Socket {
        ws,
        _onopen: onopen,
        _onmessage: onmessage,
        _onerror: onerror,
        _onclose: onclose,
    });

    // Wait for the connection to open (or fail)
    open_rx
        .await
        .map_err(|_| WsError::Terminal("open channel dropped".to_string()))??;

    Ok((
        WsSender {
            socket: Rc::clone(&socket),
        },
        WsReceiver {
            rx: msg_rx,
            _socket: socket,
        },
    ))
}

#[cfg(test)]
mod tests {
    use futures::{pin_mut, poll};
    use wasm_bindgen_test::wasm_bindgen_test;
    use web_sys::Event;

    use super::*;

    /// Nothing listens here, so the handshake stays pending until a test drives
    /// it with a synthetic event.
    const UNREACHABLE: &str = "ws://127.0.0.1:65000/";

    #[wasm_bindgen_test]
    async fn a_cancelled_handshake_clears_the_handlers() {
        let ws = WebSocket::new(UNREACHABLE).unwrap();

        {
            let connecting = handshake(ws.clone());
            pin_mut!(connecting);
            assert!(poll!(connecting.as_mut()).is_pending());
            assert!(ws.onopen().is_some());
        }

        assert!(ws.onopen().is_none());
        assert!(ws.onmessage().is_none());
        assert!(ws.onerror().is_none());
        assert!(ws.onclose().is_none());
        assert_ne!(ws.ready_state(), WebSocket::CONNECTING);
    }

    /// Node has no `ErrorEvent` constructor, and the handler ignores its
    /// argument, so a plain event of the same type drives the same path.
    #[wasm_bindgen_test]
    async fn a_rejected_handshake_clears_the_handlers() {
        let ws = WebSocket::new(UNREACHABLE).unwrap();

        let connecting = handshake(ws.clone());
        pin_mut!(connecting);
        assert!(poll!(connecting.as_mut()).is_pending());

        ws.dispatch_event(&Event::new("error").unwrap()).unwrap();

        assert!(matches!(connecting.await, Err(WsError::NotSupported(_))));

        assert!(ws.onopen().is_none());
        assert!(ws.onmessage().is_none());
        assert!(ws.onerror().is_none());
        assert!(ws.onclose().is_none());
    }

    #[wasm_bindgen_test]
    async fn an_open_socket_keeps_its_handlers_until_both_halves_drop() {
        let ws = WebSocket::new(UNREACHABLE).unwrap();

        let connecting = handshake(ws.clone());
        pin_mut!(connecting);
        assert!(poll!(connecting.as_mut()).is_pending());

        ws.dispatch_event(&Event::new("open").unwrap()).unwrap();

        let (sender, receiver) = connecting.await.unwrap();
        assert!(ws.onmessage().is_some());

        drop(sender);
        assert!(ws.onmessage().is_some());

        drop(receiver);
        assert!(ws.onmessage().is_none());
    }
}
