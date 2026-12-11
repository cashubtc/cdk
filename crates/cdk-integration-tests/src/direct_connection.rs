//! In-process [`MintConnector`] backed directly by a [`Mint`], for tests.
//!
//! `DirectMintConnection` is the client-side counterpart to a local mint: it
//! implements [`MintConnector`] by forwarding to the mint's
//! [`MintServer`](cdk::mint::MintServer) implementation, so no HTTP transport is
//! involved. `MintServer` speaks [`QuoteId`](cdk::mint::QuoteId), so this type
//! owns the `String` conversions that a wallet-side connector needs, the same
//! work an HTTP client does when it parses an id off the wire. It is a test
//! helper, so it lives here rather than in `cdk`.

use std::fmt::{Debug, Formatter};
use std::sync::Arc;

use async_trait::async_trait;
use cdk::mint::{Mint, MintServer};
use cdk::nuts::{
    BatchCheckMintQuoteRequest, BatchMintRequest, CheckStateRequest, CheckStateResponse, Id,
    KeySet, KeysetResponse, MeltRequest, MintInfo, MintRequest, MintResponse, PaymentMethod,
    RestoreRequest, RestoreResponse, SwapRequest, SwapResponse,
};
use cdk::wallet::{AuthWallet, LnurlPayInvoiceResponse, LnurlPayResponse, MintConnector};
use cdk::Error;
use cdk_common::{
    MeltQuoteCreateResponse, MeltQuoteRequest, MeltQuoteResponse, MintQuoteRequest,
    MintQuoteResponse,
};
use tokio::sync::{Mutex, Notify, RwLock};

struct SwapResponseLoss {
    armed: bool,
    replay_cached: bool,
    cached: Option<(String, SwapResponse)>,
}

struct MintResponseLoss {
    armed: bool,
    replay_cached: bool,
    cached: Option<(String, MintResponse)>,
}

struct QuoteStatusPause {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

struct InFlightSwapBarrier {
    armed: bool,
    in_flight: bool,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    completed: Arc<Notify>,
    cached: Option<(String, SwapResponse)>,
}

/// A [`MintConnector`] that talks to a [`Mint`] in-process instead of over HTTP.
pub struct DirectMintConnection {
    /// The wrapped mint.
    pub mint: Arc<Mint>,
    auth_wallet: Arc<RwLock<Option<AuthWallet>>>,
    swap_response_loss: Option<Mutex<SwapResponseLoss>>,
    swap_in_flight_barrier: Option<Arc<Mutex<InFlightSwapBarrier>>>,
    mint_response_loss: Option<Mutex<MintResponseLoss>>,
    mint_quote_status_fail_once: Mutex<bool>,
    mint_quote_status_pause: Mutex<Option<QuoteStatusPause>>,
    restore_disabled: bool,
}

impl DirectMintConnection {
    /// Create a new connection wrapping the given [`Mint`].
    pub fn new(mint: Arc<Mint>) -> Self {
        Self {
            mint,
            auth_wallet: Arc::new(RwLock::new(None)),
            swap_response_loss: None,
            swap_in_flight_barrier: None,
            mint_response_loss: None,
            mint_quote_status_fail_once: Mutex::new(false),
            mint_quote_status_pause: Mutex::new(None),
            restore_disabled: false,
        }
    }

    /// Fail the next `get_mint_quote_status` call once with a transient error.
    pub fn with_mint_quote_status_fail_once(mut self) -> Self {
        self.mint_quote_status_fail_once = Mutex::new(true);
        self
    }

    /// Pause the next `get_mint_quote_status` call until `release` is notified,
    /// signaling `entered` once paused. Subsequent calls proceed immediately.
    pub fn with_mint_quote_status_pause_once(
        mut self,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    ) -> Self {
        self.mint_quote_status_pause = Mutex::new(Some(QuoteStatusPause { entered, release }));
        self
    }

    /// Simulate a swap request that times out while still before the mint's
    /// first `PENDING` commit; subsequent replays also time out until `release`
    /// fires and the real mint finishes the original swap (notifying `completed`).
    pub fn with_swap_in_flight_barrier(
        mut self,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        completed: Arc<Notify>,
    ) -> Self {
        self.swap_in_flight_barrier = Some(Arc::new(Mutex::new(InFlightSwapBarrier {
            armed: true,
            in_flight: false,
            entered,
            release,
            completed,
            cached: None,
        })));
        self
    }

    /// Lose the next successful swap response; optionally cache it for exact
    /// request-keyed NUT-19 replay.
    pub fn with_swap_response_loss(mut self, replay_cached: bool) -> Self {
        self.swap_response_loss = Some(Mutex::new(SwapResponseLoss {
            armed: true,
            replay_cached,
            cached: None,
        }));
        self
    }

    /// Lose the next successful single-mint response; optionally cache it for
    /// exact request-keyed NUT-19 replay.
    pub fn with_mint_response_loss(mut self, replay_cached: bool) -> Self {
        self.mint_response_loss = Some(Mutex::new(MintResponseLoss {
            armed: true,
            replay_cached,
            cached: None,
        }));
        self
    }

    /// Simulate a mint that does not expose NUT-09 `/restore`.
    pub fn with_restore_disabled(mut self) -> Self {
        self.restore_disabled = true;
        self
    }
}

impl Debug for DirectMintConnection {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "DirectMintConnection")
    }
}

#[async_trait]
impl MintConnector for DirectMintConnection {
    async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, Error> {
        Err(Error::Custom(
            "DNS TXT resolution is not supported by DirectMintConnection".to_string(),
        ))
    }

    async fn fetch_lnurl_pay_request(&self, _url: &str) -> Result<LnurlPayResponse, Error> {
        Err(Error::Custom(
            "Lightning address is not supported by DirectMintConnection".to_string(),
        ))
    }

    async fn fetch_lnurl_invoice(&self, _url: &str) -> Result<LnurlPayInvoiceResponse, Error> {
        Err(Error::Custom(
            "Lightning address is not supported by DirectMintConnection".to_string(),
        ))
    }

    async fn get_mint_keys(&self) -> Result<Vec<KeySet>, Error> {
        self.mint.get_mint_keys().await
    }

    async fn get_mint_keyset(&self, keyset_id: Id) -> Result<KeySet, Error> {
        self.mint.get_mint_keyset(keyset_id).await
    }

    async fn get_mint_keysets(&self) -> Result<KeysetResponse, Error> {
        self.mint.get_mint_keysets().await
    }

    async fn post_mint_quote(
        &self,
        request: MintQuoteRequest,
    ) -> Result<MintQuoteResponse<String>, Error> {
        self.mint.post_mint_quote(request).await.map(Into::into)
    }

    async fn get_mint_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MintQuoteResponse<String>, Error> {
        {
            let mut fail = self.mint_quote_status_fail_once.lock().await;
            if *fail {
                *fail = false;
                return Err(Error::Custom(
                    "Simulated transient quote status failure".to_owned(),
                ));
            }
        }
        let pause = self.mint_quote_status_pause.lock().await.take();
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        let quote_id = quote_id.parse()?;

        self.mint
            .get_mint_quote_status(&method, &quote_id)
            .await
            .map(Into::into)
    }

    async fn post_mint(
        &self,
        method: &PaymentMethod,
        request: MintRequest<String>,
    ) -> Result<MintResponse, Error> {
        if let Some(loss) = &self.mint_response_loss {
            let mut loss = loss.lock().await;
            let request_key = serde_json::to_string(&request)?;
            if let Some((cached_key, response)) = loss.cached.as_ref() {
                if cached_key == &request_key {
                    return Ok(response.clone());
                }
            }
            if loss.armed {
                let response = self.mint.post_mint(method, request.try_into()?).await?;
                loss.armed = false;
                if loss.replay_cached {
                    loss.cached = Some((request_key, response));
                }
                return Err(Error::Custom("Simulated lost mint response".to_owned()));
            }
        }
        self.mint.post_mint(method, request.try_into()?).await
    }

    async fn post_batch_check_mint_quote_status(
        &self,
        method: &PaymentMethod,
        request: BatchCheckMintQuoteRequest<String>,
    ) -> Result<Vec<MintQuoteResponse<String>>, Error> {
        self.mint
            .post_batch_check_mint_quote_status(method, request.try_into()?)
            .await
            .map(|responses| responses.into_iter().map(Into::into).collect())
    }

    async fn post_batch_mint(
        &self,
        method: &PaymentMethod,
        request: BatchMintRequest<String>,
    ) -> Result<MintResponse, Error> {
        self.mint.post_batch_mint(method, request.try_into()?).await
    }

    async fn post_melt_quote(
        &self,
        request: MeltQuoteRequest,
    ) -> Result<MeltQuoteCreateResponse<String>, Error> {
        self.mint
            .post_melt_quote(&request.method(), request)
            .await
            .map(Into::into)
    }

    async fn get_melt_quote_status(
        &self,
        method: PaymentMethod,
        quote_id: &str,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let quote_id = quote_id.parse()?;

        self.mint
            .get_melt_quote_status(&method, &quote_id)
            .await
            .map(Into::into)
    }

    /// Mirrors the HTTP transport's choice: answer with the pending response
    /// when the request asked for it or the method cannot settle in band,
    /// otherwise wait for settlement.
    async fn post_melt(
        &self,
        method: &PaymentMethod,
        request: MeltRequest<String>,
    ) -> Result<MeltQuoteResponse<String>, Error> {
        let prefer_async = request.is_prefer_async();
        let pending = self.mint.post_melt(method, request.try_into()?).await?;

        if prefer_async || pending.requires_async_response() {
            Ok(pending.into_pending_response().into())
        } else {
            pending.await.map(Into::into)
        }
    }

    async fn post_swap(&self, request: SwapRequest) -> Result<SwapResponse, Error> {
        if let Some(barrier) = &self.swap_in_flight_barrier {
            let mut guard = barrier.lock().await;
            let request_key = serde_json::to_string(&request)?;
            if let Some((cached_key, response)) = guard.cached.as_ref() {
                if cached_key == &request_key {
                    return Ok(response.clone());
                }
            }
            if guard.in_flight {
                return Err(Error::HttpError(
                    None,
                    "Simulated in-flight swap timeout".to_owned(),
                ));
            }
            if guard.armed {
                guard.armed = false;
                guard.in_flight = true;
                let mint = Arc::clone(&self.mint);
                let barrier_clone = Arc::clone(barrier);
                let release = Arc::clone(&guard.release);
                let completed = Arc::clone(&guard.completed);
                guard.entered.notify_one();
                tokio::spawn(async move {
                    release.notified().await;
                    let response = mint
                        .post_swap(request)
                        .await
                        .expect("delayed swap should commit cleanly");
                    let mut guard = barrier_clone.lock().await;
                    guard.in_flight = false;
                    guard.cached = Some((request_key, response));
                    completed.notify_one();
                });
                return Err(Error::HttpError(
                    None,
                    "Simulated pre-PENDING swap timeout".to_owned(),
                ));
            }
        }
        if let Some(loss) = &self.swap_response_loss {
            let mut loss = loss.lock().await;
            let request_key = serde_json::to_string(&request)?;
            if let Some((cached_key, response)) = loss.cached.as_ref() {
                if cached_key == &request_key {
                    return Ok(response.clone());
                }
            }
            if loss.armed {
                let response = self.mint.post_swap(request).await?;
                loss.armed = false;
                if loss.replay_cached {
                    loss.cached = Some((request_key, response));
                }
                return Err(Error::Custom("Simulated lost swap response".to_owned()));
            }
        }
        self.mint.post_swap(request).await
    }

    async fn get_mint_info(&self) -> Result<MintInfo, Error> {
        self.mint.get_mint_info().await
    }

    async fn post_check_state(
        &self,
        request: CheckStateRequest,
    ) -> Result<CheckStateResponse, Error> {
        self.mint.post_check_state(request).await
    }

    async fn post_restore(&self, request: RestoreRequest) -> Result<RestoreResponse, Error> {
        if self.restore_disabled {
            return Err(Error::Custom("NUT-09 restore disabled".to_owned()));
        }
        self.mint.post_restore(request).await
    }

    async fn get_auth_wallet(&self) -> Option<AuthWallet> {
        self.auth_wallet.read().await.clone()
    }

    async fn set_auth_wallet(&self, wallet: Option<AuthWallet>) {
        *self.auth_wallet.write().await = wallet;
    }
}
