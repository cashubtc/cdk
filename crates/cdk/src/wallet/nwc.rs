//! Nostr Wallet Connect (NIP-47) integration for the CDK wallet.
//!
//! This module bridges the transport-agnostic [`cdk_nostr::nwc`] wallet service to a
//! Cashu [`Wallet`]. [`WalletNwcHandler`] implements [`cdk_nostr::nwc::NwcRequestHandler`]
//! by mapping each NIP-47 command onto wallet operations:
//!
//! | NIP-47 command      | Wallet operation                                   |
//! |---------------------|----------------------------------------------------|
//! | `get_info`          | static capability advertisement                    |
//! | `get_balance`       | [`Wallet::total_balance`]                           |
//! | `make_invoice`      | [`Wallet::mint_quote`] (bolt11)                     |
//! | `pay_invoice`       | [`Wallet::melt_quote`] + [`Wallet::prepare_melt`]   |
//! | `lookup_invoice`    | transaction history + active mint/melt quotes      |
//! | `list_transactions` | [`Wallet::list_transactions`]                       |
//!
//! ## Units
//!
//! All NIP-47 amounts are **millisatoshis**. Cashu wallets denominated in `Sat`
//! are converted with a ×1000 factor; sub-satoshi millisat amounts that cannot
//! be represented exactly are rejected rather than silently rounded. Only `Sat`
//! and `Msat` wallets are supported.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use bitcoin::bip32::{ChildNumber, DerivationPath, Xpriv};
use bitcoin::Network;
use cdk_common::nut00::KnownMethod;
use cdk_common::wallet::{
    MeltQuote, MintQuote, Transaction, TransactionDirection, TransactionStatus,
};
use cdk_common::{MeltQuoteState, MintQuoteState, PaymentMethod, SECP256K1};
use cdk_nostr::nwc::nip47::{
    ErrorCode, GetBalanceResponse, GetInfoResponse, ListTransactionsRequest, LookupInvoiceRequest,
    LookupInvoiceResponse, MakeInvoiceRequest, MakeInvoiceResponse, Method, NIP47Error,
    PayInvoiceRequest, PayInvoiceResponse, TransactionType,
};
use cdk_nostr::nwc::service::SUPPORTED_METHODS;
use lightning_invoice::Bolt11Invoice;
use nostr::prelude::Timestamp;
use tracing::instrument;

use crate::error::Error;
use crate::nuts::{CurrencyUnit, SecretKey};
use crate::{amount, Amount, Wallet};

/// Derive the NWC wallet-service secret key from a wallet seed.
///
/// Uses NIP-06 BIP-32 derivation under account index `1`
/// (`m/44'/1237'/1'/0/0`), keeping it distinct from the npub.cash key
/// (`m/44'/1237'/0'/0/0`) so a single seed yields independent identities. The
/// derived key never equals raw seed material, so it cannot be used to recover
/// the seed. Deriving from the seed keeps the connection URI stable across
/// restarts.
///
/// # Errors
///
/// Returns an error if the key derivation fails.
pub fn derive_nwc_secret_key_from_seed(seed: &[u8; 64]) -> Result<SecretKey, Error> {
    let path = DerivationPath::from(vec![
        ChildNumber::from_hardened_idx(44)?,
        ChildNumber::from_hardened_idx(1237)?,
        ChildNumber::from_hardened_idx(1)?,
        ChildNumber::from_normal_idx(0)?,
        ChildNumber::from_normal_idx(0)?,
    ]);

    let xpriv = Xpriv::new_master(Network::Bitcoin, seed)?;

    Ok(SecretKey::from(
        xpriv.derive_priv(&SECP256K1, &path)?.private_key,
    ))
}

impl Wallet {
    /// Derive the NWC wallet-service secret key from this wallet's seed.
    ///
    /// See [`derive_nwc_secret_key_from_seed`] for the derivation path.
    ///
    /// # Errors
    ///
    /// Returns an error if the key derivation fails.
    pub fn derive_nwc_secret_key(&self) -> Result<SecretKey, Error> {
        derive_nwc_secret_key_from_seed(&self.seed)
    }

    /// Build a [`WalletNwcHandler`] for this wallet.
    ///
    /// `max_payment_msat` optionally caps the amount of any single `pay_invoice`
    /// request (in millisatoshis); pass `None` for no cap.
    pub fn nwc_handler(self: &Arc<Self>, max_payment_msat: Option<u64>) -> WalletNwcHandler {
        WalletNwcHandler::new(Arc::clone(self), max_payment_msat)
    }
}

/// A [`cdk_nostr::nwc::NwcRequestHandler`] backed by a Cashu [`Wallet`].
#[derive(Debug, Clone)]
pub struct WalletNwcHandler {
    wallet: Arc<Wallet>,
    max_payment_msat: Option<u64>,
}

impl WalletNwcHandler {
    /// Create a new handler.
    ///
    /// `max_payment_msat` optionally caps the amount of any single `pay_invoice`
    /// request (in millisatoshis).
    pub fn new(wallet: Arc<Wallet>, max_payment_msat: Option<u64>) -> Self {
        Self {
            wallet,
            max_payment_msat,
        }
    }
}

/// Build a NIP-47 error with the given code.
fn nip47_err(code: ErrorCode, message: impl Into<String>) -> NIP47Error {
    NIP47Error {
        code,
        message: message.into(),
    }
}

/// Map an [`Amount`] conversion error to a NIP-47 error.
fn amount_conversion_error(err: amount::Error, unit: &CurrencyUnit) -> NIP47Error {
    match err {
        amount::Error::CannotConvertUnits => {
            nip47_err(ErrorCode::Other, format!("unsupported wallet unit: {unit}"))
        }
        amount::Error::AmountOverflow => nip47_err(
            ErrorCode::Internal,
            "amount overflow converting wallet units",
        ),
        other => nip47_err(ErrorCode::Internal, other.to_string()),
    }
}

/// Convert a wallet [`Amount`] to millisatoshis for the given unit.
fn amount_to_msat(amount: Amount, unit: &CurrencyUnit) -> Result<u64, NIP47Error> {
    let value = u64::from(amount);
    Amount::new(value, unit.clone())
        .to_msat()
        .map_err(|e| amount_conversion_error(e, unit))
}

/// Convert millisatoshis to a wallet [`Amount`] for the given unit.
///
/// For `Sat` wallets, millisat amounts that are not whole satoshis are rejected
/// rather than rounded.
fn msat_to_amount(msat: u64, unit: &CurrencyUnit) -> Result<Amount, NIP47Error> {
    if unit == &CurrencyUnit::Sat && msat % 1000 != 0 {
        return Err(nip47_err(
            ErrorCode::Other,
            "sub-satoshi amounts are not supported by this wallet",
        ));
    }

    let amount = Amount::new(msat, CurrencyUnit::Msat);
    match unit {
        CurrencyUnit::Sat => amount.to_sat().map(Amount::from),
        CurrencyUnit::Msat => amount.to_msat().map(Amount::from),
        other => amount.convert_to(other).map(Into::into),
    }
    .map_err(|e| amount_conversion_error(e, unit))
}

/// Extract the hex payment hash from a bolt11 invoice string.
fn payment_hash_of(invoice: &str) -> Option<String> {
    Bolt11Invoice::from_str(invoice)
        .ok()
        .map(|i| i.payment_hash().to_string())
}

/// Extract the creation timestamp from a bolt11 invoice string.
fn invoice_created_at(invoice: &str) -> Option<Timestamp> {
    Bolt11Invoice::from_str(invoice)
        .ok()
        .map(|i| Timestamp::from(i.duration_since_epoch().as_secs()))
}

/// Map a wallet [`Error`] from a melt operation to the appropriate NIP-47 code.
fn melt_error(err: &Error) -> NIP47Error {
    match err {
        Error::InsufficientFunds => nip47_err(
            ErrorCode::InsufficientBalance,
            "insufficient balance to pay invoice",
        ),
        Error::PaymentFailed => nip47_err(ErrorCode::PaymentFailed, "payment failed"),
        other => nip47_err(ErrorCode::Internal, other.to_string()),
    }
}

/// Map a wallet [`Error`] from a mint quote operation to the appropriate NIP-47 code.
fn mint_quote_error(err: &Error) -> NIP47Error {
    match err {
        Error::InvoiceDescriptionUnsupported => nip47_err(
            ErrorCode::Other,
            "mint does not support invoice descriptions for bolt11 mint quotes",
        ),
        Error::UnsupportedUnit => nip47_err(
            ErrorCode::Other,
            "wallet unit is not supported by this mint for bolt11 mint quotes",
        ),
        other => nip47_err(ErrorCode::Internal, other.to_string()),
    }
}

#[derive(Debug, Clone, Copy)]
enum TransactionQuote<'a> {
    Mint(&'a MintQuote),
    Melt(&'a MeltQuote),
}

fn transaction_status_to_nip47(
    status: TransactionStatus,
) -> cdk_nostr::nwc::nip47::TransactionState {
    match status {
        TransactionStatus::Pending => cdk_nostr::nwc::nip47::TransactionState::Pending,
        TransactionStatus::Completed => cdk_nostr::nwc::nip47::TransactionState::Settled,
        TransactionStatus::Failed => cdk_nostr::nwc::nip47::TransactionState::Failed,
    }
}

fn mint_quote_state_to_nip47(state: MintQuoteState) -> cdk_nostr::nwc::nip47::TransactionState {
    match state {
        MintQuoteState::Unpaid => cdk_nostr::nwc::nip47::TransactionState::Pending,
        MintQuoteState::Paid | MintQuoteState::Issued => {
            cdk_nostr::nwc::nip47::TransactionState::Settled
        }
    }
}

fn melt_quote_state_to_nip47(state: MeltQuoteState) -> cdk_nostr::nwc::nip47::TransactionState {
    match state {
        MeltQuoteState::Paid => cdk_nostr::nwc::nip47::TransactionState::Settled,
        MeltQuoteState::Failed => cdk_nostr::nwc::nip47::TransactionState::Failed,
        MeltQuoteState::Unpaid | MeltQuoteState::Pending | MeltQuoteState::Unknown => {
            cdk_nostr::nwc::nip47::TransactionState::Pending
        }
    }
}

fn transaction_state(
    tx: &Transaction,
    quote: Option<TransactionQuote<'_>>,
) -> cdk_nostr::nwc::nip47::TransactionState {
    match (tx.direction, quote) {
        (TransactionDirection::Incoming, Some(TransactionQuote::Mint(quote))) => {
            match quote.state {
                MintQuoteState::Unpaid if tx.status == TransactionStatus::Completed => {
                    cdk_nostr::nwc::nip47::TransactionState::Settled
                }
                state => mint_quote_state_to_nip47(state),
            }
        }
        (TransactionDirection::Outgoing, Some(TransactionQuote::Melt(quote))) => {
            match quote.state {
                MeltQuoteState::Unpaid => transaction_status_to_nip47(tx.status),
                state => melt_quote_state_to_nip47(state),
            }
        }
        _ => transaction_status_to_nip47(tx.status),
    }
}

/// Convert a wallet [`Transaction`] into a NIP-47 transaction object.
fn transaction_to_nip47(
    tx: &Transaction,
    unit: &CurrencyUnit,
    quote: Option<TransactionQuote<'_>>,
) -> Result<LookupInvoiceResponse, NIP47Error> {
    let transaction_type = match tx.direction {
        TransactionDirection::Incoming => TransactionType::Incoming,
        TransactionDirection::Outgoing => TransactionType::Outgoing,
    };

    let payment_hash = tx
        .payment_request
        .as_deref()
        .and_then(payment_hash_of)
        .unwrap_or_default();

    let state = transaction_state(tx, quote);
    let settled_at = (state == cdk_nostr::nwc::nip47::TransactionState::Settled
        && tx.status == TransactionStatus::Completed
        && tx.saga_id.is_none())
    .then_some(Timestamp::from(tx.timestamp));

    Ok(LookupInvoiceResponse {
        transaction_type: Some(transaction_type),
        state: Some(state),
        invoice: tx.payment_request.clone(),
        description: tx.memo.clone(),
        description_hash: None,
        preimage: tx.payment_proof.clone(),
        payment_hash,
        amount: amount_to_msat(tx.amount, unit)?,
        fees_paid: amount_to_msat(tx.fee, unit)?,
        created_at: Timestamp::from(tx.timestamp),
        expires_at: None,
        settled_at,
        metadata: None,
    })
}

/// Convert an active wallet melt quote into an outgoing NIP-47 transaction.
fn melt_quote_to_nip47(
    quote: &MeltQuote,
    unit: &CurrencyUnit,
    payment_hash: String,
) -> Result<LookupInvoiceResponse, NIP47Error> {
    let created_at = invoice_created_at(&quote.request).unwrap_or_else(|| Timestamp::from(0));

    Ok(LookupInvoiceResponse {
        transaction_type: Some(TransactionType::Outgoing),
        state: Some(melt_quote_state_to_nip47(quote.state)),
        invoice: Some(quote.request.clone()),
        description: None,
        description_hash: None,
        preimage: None,
        payment_hash,
        amount: amount_to_msat(quote.amount, unit)?,
        fees_paid: amount_to_msat(quote.fee_reserve, unit)?,
        created_at,
        expires_at: Some(Timestamp::from(quote.expiry)),
        settled_at: None,
        metadata: None,
    })
}

/// Convert an active wallet mint quote into an incoming NIP-47 transaction.
fn mint_quote_to_nip47(
    quote: &MintQuote,
    unit: &CurrencyUnit,
    payment_hash: String,
) -> Result<LookupInvoiceResponse, NIP47Error> {
    let amount = quote
        .amount
        .map(|a| amount_to_msat(a, unit))
        .transpose()?
        .unwrap_or_default();
    let created_at = invoice_created_at(&quote.request).unwrap_or_else(|| Timestamp::from(0));

    Ok(LookupInvoiceResponse {
        transaction_type: Some(TransactionType::Incoming),
        state: Some(mint_quote_state_to_nip47(quote.state)),
        invoice: Some(quote.request.clone()),
        description: None,
        description_hash: None,
        preimage: None,
        payment_hash,
        amount,
        fees_paid: 0,
        created_at,
        expires_at: Some(Timestamp::from(quote.expiry)),
        settled_at: None,
        metadata: None,
    })
}

fn direction_matches(
    requested: Option<TransactionDirection>,
    candidate: TransactionDirection,
) -> bool {
    requested.is_none_or(|requested| requested == candidate)
}

fn timestamp_matches(timestamp: u64, from: Option<u64>, until: Option<u64>) -> bool {
    from.is_none_or(|from| timestamp >= from) && until.is_none_or(|until| timestamp <= until)
}

fn transaction_time_matches(
    transaction: &LookupInvoiceResponse,
    from: Option<u64>,
    until: Option<u64>,
) -> bool {
    timestamp_matches(transaction.created_at.as_secs(), from, until)
}

fn should_include_transaction(transaction: &LookupInvoiceResponse, include_unpaid: bool) -> bool {
    include_unpaid
        || transaction.transaction_type != Some(TransactionType::Incoming)
        || transaction.state != Some(cdk_nostr::nwc::nip47::TransactionState::Pending)
}

fn sort_nip47_transactions(transactions: &mut [LookupInvoiceResponse]) {
    transactions.sort_by(|a, b| {
        b.created_at
            .as_secs()
            .cmp(&a.created_at.as_secs())
            .then_with(|| a.payment_hash.cmp(&b.payment_hash))
    });
}

#[async_trait]
impl cdk_nostr::nwc::NwcRequestHandler for WalletNwcHandler {
    #[instrument(skip(self))]
    async fn get_info(&self) -> Result<GetInfoResponse, NIP47Error> {
        let methods = SUPPORTED_METHODS
            .iter()
            .filter_map(|m| Method::from_str(m).ok())
            .collect();

        Ok(GetInfoResponse {
            alias: Some("CDK Cashu Wallet".to_string()),
            color: None,
            pubkey: None,
            network: Some("mainnet".to_string()),
            block_height: None,
            block_hash: None,
            methods,
            notifications: Vec::new(),
        })
    }

    #[instrument(skip(self))]
    async fn get_balance(&self) -> Result<GetBalanceResponse, NIP47Error> {
        let balance = self
            .wallet
            .total_balance()
            .await
            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

        Ok(GetBalanceResponse {
            balance: amount_to_msat(balance, &self.wallet.unit)?,
        })
    }

    #[instrument(skip(self, request))]
    async fn make_invoice(
        &self,
        request: MakeInvoiceRequest,
    ) -> Result<MakeInvoiceResponse, NIP47Error> {
        if request.description_hash.is_some() {
            return Err(nip47_err(
                ErrorCode::Other,
                "description_hash is not supported by Cashu mint quotes",
            ));
        }

        if request.expiry.is_some() {
            return Err(nip47_err(
                ErrorCode::Other,
                "expiry is not supported by Cashu mint quotes",
            ));
        }

        let amount = msat_to_amount(request.amount, &self.wallet.unit)?;

        let quote = self
            .wallet
            .mint_quote(
                PaymentMethod::Known(KnownMethod::Bolt11),
                Some(amount),
                request.description.clone(),
                None,
            )
            .await
            .map_err(|e| mint_quote_error(&e))?;

        let payment_hash = payment_hash_of(&quote.request);

        Ok(MakeInvoiceResponse {
            invoice: quote.request,
            payment_hash,
            description: request.description,
            description_hash: request.description_hash,
            preimage: None,
            amount: Some(request.amount),
            created_at: None,
            expires_at: Some(Timestamp::from(quote.expiry)),
        })
    }

    #[instrument(skip(self, request))]
    async fn pay_invoice(
        &self,
        request: PayInvoiceRequest,
    ) -> Result<PayInvoiceResponse, NIP47Error> {
        let invoice = Bolt11Invoice::from_str(&request.invoice)
            .map_err(|e| nip47_err(ErrorCode::Other, format!("invalid bolt11 invoice: {e}")))?;

        // The invoice must carry its own amount: paying amountless invoices
        // would require an amount override, which is not supported here.
        let invoice_msat = invoice.amount_milli_satoshis().ok_or_else(|| {
            nip47_err(
                ErrorCode::Other,
                "amountless invoices are not supported; invoice must specify an amount",
            )
        })?;

        // A redundant `amount` is accepted only when it matches the invoice;
        // a mismatch is rejected rather than silently paying a different sum.
        if let Some(requested) = request.amount {
            if requested != invoice_msat {
                return Err(nip47_err(
                    ErrorCode::Other,
                    "requested amount does not match the invoice amount",
                ));
            }
        }

        // Per-payment cap enforcement (defense in depth, before any state changes).
        if let Some(max_payment_msat) = self.max_payment_msat {
            if invoice_msat > max_payment_msat {
                return Err(nip47_err(
                    ErrorCode::QuotaExceeded,
                    "payment exceeds max_payment_msat",
                ));
            }
        }

        let quote = self
            .wallet
            .melt_quote(
                PaymentMethod::Known(KnownMethod::Bolt11),
                request.invoice.clone(),
                None,
                None,
            )
            .await
            .map_err(|e| melt_error(&e))?;

        let prepared = self
            .wallet
            .prepare_melt(&quote.id, HashMap::new())
            .await
            .map_err(|e| melt_error(&e))?;

        let finalized = prepared.confirm().await.map_err(|e| melt_error(&e))?;

        let preimage = finalized.payment_proof().unwrap_or_default().to_string();
        let fees_paid = amount_to_msat(finalized.fee_paid(), &self.wallet.unit)?;

        Ok(PayInvoiceResponse {
            preimage,
            fees_paid: Some(fees_paid),
        })
    }

    #[instrument(skip(self, request))]
    async fn lookup_invoice(
        &self,
        request: LookupInvoiceRequest,
    ) -> Result<LookupInvoiceResponse, NIP47Error> {
        let target_hash = request
            .payment_hash
            .clone()
            .or_else(|| request.invoice.as_deref().and_then(payment_hash_of))
            .ok_or_else(|| {
                nip47_err(
                    ErrorCode::Other,
                    "either payment_hash or invoice is required",
                )
            })?;

        let unit = &self.wallet.unit;

        // Stored payment transactions (incoming and outgoing).
        let transactions = self
            .wallet
            .list_transactions(None)
            .await
            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

        for tx in &transactions {
            if tx
                .payment_request
                .as_deref()
                .and_then(payment_hash_of)
                .as_deref()
                == Some(target_hash.as_str())
            {
                let transaction = match (tx.direction, tx.quote_id.as_deref()) {
                    (TransactionDirection::Incoming, Some(quote_id)) => {
                        let quote = self
                            .wallet
                            .localstore
                            .get_mint_quote(quote_id)
                            .await
                            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;
                        transaction_to_nip47(tx, unit, quote.as_ref().map(TransactionQuote::Mint))
                    }
                    (TransactionDirection::Outgoing, Some(quote_id)) => {
                        let quote = self
                            .wallet
                            .localstore
                            .get_melt_quote(quote_id)
                            .await
                            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;
                        transaction_to_nip47(tx, unit, quote.as_ref().map(TransactionQuote::Melt))
                    }
                    _ => transaction_to_nip47(tx, unit, None),
                }?;
                return Ok(transaction);
            }
        }

        // Outstanding (unpaid) invoices we issued.
        let quotes = self
            .wallet
            .get_active_mint_quotes()
            .await
            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

        for quote in quotes {
            if payment_hash_of(&quote.request).as_deref() == Some(target_hash.as_str()) {
                return mint_quote_to_nip47(&quote, unit, target_hash);
            }
        }

        // Outgoing payments that are quoted or in progress but not yet in history.
        let quotes = self
            .wallet
            .get_active_melt_quotes()
            .await
            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

        for quote in quotes {
            if payment_hash_of(&quote.request).as_deref() == Some(target_hash.as_str()) {
                return melt_quote_to_nip47(&quote, unit, target_hash);
            }
        }

        Err(nip47_err(ErrorCode::NotFound, "invoice not found"))
    }

    #[instrument(skip(self, request))]
    async fn list_transactions(
        &self,
        request: ListTransactionsRequest,
    ) -> Result<Vec<LookupInvoiceResponse>, NIP47Error> {
        let direction = request.transaction_type.map(|t| match t {
            TransactionType::Incoming => TransactionDirection::Incoming,
            TransactionType::Outgoing => TransactionDirection::Outgoing,
        });

        let unit = &self.wallet.unit;

        let from = request.from.map(|t| t.as_secs());
        let until = request.until.map(|t| t.as_secs());
        let offset = request.offset.unwrap_or(0) as usize;
        let limit = request.limit.map(|l| l as usize);
        let include_unpaid = request.unpaid.unwrap_or(false);

        let transactions = self
            .wallet
            .list_transactions(direction)
            .await
            .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

        let mint_quotes = if direction_matches(direction, TransactionDirection::Incoming) {
            self.wallet
                .localstore
                .get_mint_quotes()
                .await
                .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?
        } else {
            Vec::new()
        };
        let melt_quotes = if direction_matches(direction, TransactionDirection::Outgoing) {
            self.wallet
                .localstore
                .get_melt_quotes()
                .await
                .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?
        } else {
            Vec::new()
        };
        let mint_quotes_by_id = mint_quotes
            .iter()
            .map(|quote| (quote.id.as_str(), quote))
            .collect::<HashMap<_, _>>();
        let melt_quotes_by_id = melt_quotes
            .iter()
            .map(|quote| (quote.id.as_str(), quote))
            .collect::<HashMap<_, _>>();

        let represented_quote_ids = transactions
            .iter()
            .filter_map(|transaction| transaction.quote_id.clone())
            .collect::<HashSet<_>>();

        let mut out = Vec::new();
        for tx in transactions {
            let quote = tx
                .quote_id
                .as_deref()
                .and_then(|quote_id| match tx.direction {
                    TransactionDirection::Incoming => mint_quotes_by_id
                        .get(quote_id)
                        .copied()
                        .map(TransactionQuote::Mint),
                    TransactionDirection::Outgoing => melt_quotes_by_id
                        .get(quote_id)
                        .copied()
                        .map(TransactionQuote::Melt),
                });
            let transaction = transaction_to_nip47(&tx, unit, quote)?;
            if should_include_transaction(&transaction, include_unpaid)
                && transaction_time_matches(&transaction, from, until)
            {
                out.push(transaction);
            }
        }

        if direction_matches(direction, TransactionDirection::Incoming) {
            let quotes = self
                .wallet
                .get_active_mint_quotes()
                .await
                .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

            for quote in quotes {
                if represented_quote_ids.contains(&quote.id) {
                    continue;
                }
                if let Some(payment_hash) = payment_hash_of(&quote.request) {
                    let transaction = mint_quote_to_nip47(&quote, unit, payment_hash)?;
                    if should_include_transaction(&transaction, include_unpaid)
                        && transaction_time_matches(&transaction, from, until)
                    {
                        out.push(transaction);
                    }
                }
            }
        }

        if direction_matches(direction, TransactionDirection::Outgoing) {
            let quotes = self
                .wallet
                .get_active_melt_quotes()
                .await
                .map_err(|e| nip47_err(ErrorCode::Internal, e.to_string()))?;

            for quote in quotes {
                if represented_quote_ids.contains(&quote.id) {
                    continue;
                }
                if let Some(payment_hash) = payment_hash_of(&quote.request) {
                    let transaction = melt_quote_to_nip47(&quote, unit, payment_hash)?;
                    if transaction_time_matches(&transaction, from, until) {
                        out.push(transaction);
                    }
                }
            }
        }

        sort_nip47_transactions(&mut out);

        let transactions = out.into_iter().skip(offset);
        match limit {
            Some(limit) => Ok(transactions.take(limit).collect()),
            None => Ok(transactions.collect()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use cdk_common::database::WalletDatabase;
    use cdk_common::mint_url::MintUrl;
    use cdk_common::wallet::{MeltQuote, MintQuote};
    use cdk_common::{MeltQuoteState, MintQuoteState};

    use super::*;
    use crate::nuts::{MintInfo, MintMethodSettings, NUT04Settings, Nuts};
    use crate::wallet::test_utils::{MockMintConnector, TraceWriter};

    const TEST_BOLT11: &str = "lnbc100n1pnvpufspp5djn8hrq49r8cghwye9kqw752qjncwyfnrprhprpqk43mwcy4yfsqdq5g9kxy7fqd9h8vmmfvdjscqzzsxqyz5vqsp5uhpjt36rj75pl7jq2sshaukzfkt7uulj456s4mh7uy7l6vx7lvxs9qxpqysgqedwz08acmqwtk8g4vkwm2w78suwt2qyzz6jkkwcgrjm3r3hs6fskyhvud4fan3keru7emjm8ygqpcrwtlmhfjfmer3afs5hhwamgr4cqtactdq";

    #[tokio::test]
    async fn request_arguments_are_omitted_from_nwc_spans() {
        const MAKE_MARKER: &str = "private-make-invoice-description-hash";
        const PAY_MARKER: &str = "private-pay-invoice";
        const LOOKUP_MARKER: &str = "private-lookup-invoice";
        const MAKE_AMOUNT: u64 = 9_123_451;
        const LIST_LIMIT: u64 = 7_654_321;

        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x24; 64],
            None,
        )
        .expect("wallet");
        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let capture = TraceWriter::default();
        let subscriber = capture.subscriber();
        let guard = tracing::subscriber::set_default(subscriber);

        let _ = cdk_nostr::nwc::NwcRequestHandler::make_invoice(
            &handler,
            MakeInvoiceRequest {
                amount: MAKE_AMOUNT,
                description: None,
                description_hash: Some(MAKE_MARKER.to_string()),
                expiry: None,
            },
        )
        .await;
        let _ = cdk_nostr::nwc::NwcRequestHandler::pay_invoice(
            &handler,
            PayInvoiceRequest {
                id: None,
                invoice: PAY_MARKER.to_string(),
                amount: None,
            },
        )
        .await;
        let _ = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: None,
                invoice: Some(LOOKUP_MARKER.to_string()),
            },
        )
        .await;
        let _ = cdk_nostr::nwc::NwcRequestHandler::list_transactions(
            &handler,
            ListTransactionsRequest {
                limit: Some(LIST_LIMIT),
                ..Default::default()
            },
        )
        .await;

        drop(guard);
        let trace = capture.output();

        for span_name in [
            "make_invoice",
            "pay_invoice",
            "lookup_invoice",
            "list_transactions",
        ] {
            assert!(trace.contains(span_name));
        }
        for private_value in [
            MAKE_MARKER.to_string(),
            PAY_MARKER.to_string(),
            LOOKUP_MARKER.to_string(),
            MAKE_AMOUNT.to_string(),
            LIST_LIMIT.to_string(),
        ] {
            assert!(!trace.contains(&private_value));
        }
    }

    #[test]
    fn sat_amounts_convert_to_and_from_msat() {
        assert_eq!(
            amount_to_msat(Amount::from(5u64), &CurrencyUnit::Sat).expect("to msat"),
            5000
        );
        assert_eq!(
            amount_to_msat(Amount::from(7u64), &CurrencyUnit::Msat).expect("msat passthrough"),
            7
        );
        assert_eq!(
            msat_to_amount(5000, &CurrencyUnit::Sat).expect("from msat"),
            Amount::from(5u64)
        );
        assert_eq!(
            msat_to_amount(9, &CurrencyUnit::Msat).expect("msat passthrough"),
            Amount::from(9u64)
        );
    }

    #[test]
    fn sub_satoshi_msat_is_rejected_for_sat_wallet() {
        let err = msat_to_amount(500, &CurrencyUnit::Sat).expect_err("sub-sat rejected");
        assert_eq!(err.code, ErrorCode::Other);
    }

    #[test]
    fn nwc_service_key_is_distinct_from_npubcash_key() {
        let seed = [0x24u8; 64];
        let nwc = derive_nwc_secret_key_from_seed(&seed).expect("nwc key");

        // npub.cash uses account index 0 (`m/44'/1237'/0'/0/0`); the NWC key
        // must not collide with it.
        let npub_path = DerivationPath::from_str("m/44'/1237'/0'/0/0").expect("npub path");
        let xpriv = Xpriv::new_master(Network::Bitcoin, &seed).expect("master key");
        let npub = xpriv
            .derive_priv(&SECP256K1, &npub_path)
            .expect("derive npub")
            .private_key;

        assert_ne!(nwc.to_secret_bytes(), npub.secret_bytes());
        // Never raw seed material.
        assert_ne!(&nwc.to_secret_bytes()[..], &seed[..32]);
    }

    fn sample_transaction(timestamp: u64) -> Transaction {
        Transaction {
            mint_url: MintUrl::from_str("https://mint.example.com").expect("mint url"),
            direction: TransactionDirection::Incoming,
            amount: Amount::from(10u64),
            fee: Amount::from(1u64),
            unit: CurrencyUnit::Sat,
            ys: vec![SecretKey::generate().public_key()],
            timestamp,
            memo: Some("coffee".to_string()),
            metadata: HashMap::new(),
            quote_id: None,
            payment_request: None,
            payment_proof: None,
            payment_method: None,
            saga_id: None,
            status: TransactionStatus::Completed,
        }
    }

    #[test]
    fn transaction_maps_to_settled_nip47_object_in_msat() {
        let tx = sample_transaction(1_700_000_000);
        let mapped = transaction_to_nip47(&tx, &CurrencyUnit::Sat, None).expect("map tx");

        assert_eq!(mapped.transaction_type, Some(TransactionType::Incoming));
        assert_eq!(
            mapped.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Settled)
        );
        assert_eq!(mapped.amount, 10_000);
        assert_eq!(mapped.fees_paid, 1_000);
        assert_eq!(mapped.description.as_deref(), Some("coffee"));
        assert!(mapped.settled_at.is_some());
        assert_eq!(mapped.payment_hash, "");
    }

    #[test]
    fn saga_managed_transaction_does_not_guess_settlement_time() {
        let mut tx = sample_transaction(1_700_000_000);
        tx.saga_id = Some(uuid::Uuid::new_v4());

        let mapped = transaction_to_nip47(&tx, &CurrencyUnit::Sat, None).expect("map tx");

        assert_eq!(
            mapped.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Settled)
        );
        assert!(mapped.settled_at.is_none());
    }

    #[test]
    fn transaction_status_maps_to_nip47_state() {
        let mut tx = sample_transaction(1_700_000_000);

        tx.status = TransactionStatus::Pending;
        let pending = transaction_to_nip47(&tx, &CurrencyUnit::Sat, None).expect("map pending tx");
        assert_eq!(
            pending.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Pending)
        );
        assert!(pending.settled_at.is_none());

        tx.status = TransactionStatus::Failed;
        let failed = transaction_to_nip47(&tx, &CurrencyUnit::Sat, None).expect("map failed tx");
        assert_eq!(
            failed.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Failed)
        );
        assert!(failed.settled_at.is_none());
    }

    #[test]
    fn paid_mint_quote_overrides_saga_transaction_status() {
        let mut quote = MintQuote::new(
            "quote-id".to_string(),
            MintUrl::from_str("https://mint.example.com").expect("mint url"),
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(10u64)),
            CurrencyUnit::Sat,
            TEST_BOLT11.to_string(),
            9_999_999_999,
            None,
        );
        quote.state = MintQuoteState::Paid;

        let mut tx = sample_transaction(1_700_000_000);
        tx.quote_id = Some(quote.id.clone());
        tx.payment_request = Some(quote.request.clone());
        tx.saga_id = Some(uuid::Uuid::new_v4());

        for status in [TransactionStatus::Pending, TransactionStatus::Failed] {
            tx.status = status;
            let mapped = transaction_to_nip47(
                &tx,
                &CurrencyUnit::Sat,
                Some(TransactionQuote::Mint(&quote)),
            )
            .expect("map mint transaction");

            assert_eq!(
                mapped.state,
                Some(cdk_nostr::nwc::nip47::TransactionState::Settled)
            );
            assert!(mapped.settled_at.is_none());
        }
    }

    #[test]
    fn unpaid_melt_quote_preserves_failed_transaction_status() {
        let quote = MeltQuote {
            id: "melt-quote-id".to_string(),
            mint_url: Some(MintUrl::from_str("https://mint.example.com").expect("mint url")),
            unit: CurrencyUnit::Sat,
            amount: Amount::from(10u64),
            request: TEST_BOLT11.to_string(),
            fee_reserve: Amount::from(2u64),
            state: MeltQuoteState::Unpaid,
            expiry: 9_999_999_999,
            payment_proof: None,
            estimated_blocks: None,
            fee_index: None,
            payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
            used_by_operation: None,
            version: 0,
        };
        let mut tx = sample_transaction(1_700_000_000);
        tx.direction = TransactionDirection::Outgoing;
        tx.quote_id = Some(quote.id.clone());
        tx.payment_request = Some(quote.request.clone());
        tx.saga_id = Some(uuid::Uuid::new_v4());
        tx.status = TransactionStatus::Failed;

        let mapped = transaction_to_nip47(
            &tx,
            &CurrencyUnit::Sat,
            Some(TransactionQuote::Melt(&quote)),
        )
        .expect("map melt transaction");

        assert_eq!(
            mapped.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Failed)
        );
    }

    #[tokio::test]
    async fn list_transactions_keeps_newest_first_before_pagination() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");

        localstore
            .add_transaction(sample_transaction(1_700_000_000))
            .await
            .expect("add older transaction");
        localstore
            .add_transaction(sample_transaction(1_700_000_100))
            .await
            .expect("add newer transaction");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let transactions = cdk_nostr::nwc::NwcRequestHandler::list_transactions(
            &handler,
            ListTransactionsRequest {
                limit: Some(1),
                ..Default::default()
            },
        )
        .await
        .expect("list transactions");

        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].created_at.as_secs(), 1_700_000_100);
    }

    #[tokio::test]
    async fn list_transactions_filters_unpaid_stored_transactions_by_default() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let completed = sample_transaction(1_700_000_000);
        let mut pending = sample_transaction(1_700_000_100);
        pending.status = TransactionStatus::Pending;
        let mut failed = sample_transaction(1_700_000_200);
        failed.status = TransactionStatus::Failed;

        for transaction in [completed, pending, failed] {
            localstore
                .add_transaction(transaction)
                .await
                .expect("add transaction");
        }

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let transactions =
            cdk_nostr::nwc::NwcRequestHandler::list_transactions(&handler, Default::default())
                .await
                .expect("list transactions");
        assert_eq!(transactions.len(), 2);
        assert!(transactions.iter().any(|transaction| transaction.state
            == Some(cdk_nostr::nwc::nip47::TransactionState::Settled)));
        assert!(!transactions.iter().any(|transaction| transaction.state
            == Some(cdk_nostr::nwc::nip47::TransactionState::Pending)));
        assert!(transactions.iter().any(|transaction| transaction.state
            == Some(cdk_nostr::nwc::nip47::TransactionState::Failed)));

        let transactions = cdk_nostr::nwc::NwcRequestHandler::list_transactions(
            &handler,
            ListTransactionsRequest {
                unpaid: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("list transactions with unpaid");
        assert_eq!(transactions.len(), 3);
        assert!(transactions.iter().any(|transaction| transaction.state
            == Some(cdk_nostr::nwc::nip47::TransactionState::Pending)));
    }

    #[tokio::test]
    async fn list_transactions_omits_active_quotes_unless_unpaid_requested() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");

        localstore
            .add_mint_quote(MintQuote::new(
                "quote-id".to_string(),
                mint_url,
                PaymentMethod::Known(KnownMethod::Bolt11),
                Some(Amount::from(10u64)),
                CurrencyUnit::Sat,
                TEST_BOLT11.to_string(),
                9_999_999_999,
                None,
            ))
            .await
            .expect("add mint quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let transactions =
            cdk_nostr::nwc::NwcRequestHandler::list_transactions(&handler, Default::default())
                .await
                .expect("list transactions");

        assert!(transactions.is_empty());
    }

    #[tokio::test]
    async fn list_transactions_includes_paid_mint_quote_without_unpaid_flag() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");
        let mut quote = MintQuote::new(
            "quote-id".to_string(),
            mint_url,
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(10u64)),
            CurrencyUnit::Sat,
            TEST_BOLT11.to_string(),
            9_999_999_999,
            None,
        );
        quote.state = MintQuoteState::Paid;
        quote.amount_paid = Amount::from(10u64);
        localstore
            .add_mint_quote(quote)
            .await
            .expect("add mint quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let transactions =
            cdk_nostr::nwc::NwcRequestHandler::list_transactions(&handler, Default::default())
                .await
                .expect("list transactions");

        assert_eq!(transactions.len(), 1);
        assert_eq!(
            transactions[0].state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Settled)
        );
        assert!(transactions[0].settled_at.is_none());
    }

    #[tokio::test]
    async fn failed_mint_saga_does_not_duplicate_paid_quote() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");
        let mut quote = MintQuote::new(
            "quote-id".to_string(),
            mint_url,
            PaymentMethod::Known(KnownMethod::Bolt11),
            Some(Amount::from(10u64)),
            CurrencyUnit::Sat,
            TEST_BOLT11.to_string(),
            9_999_999_999,
            None,
        );
        quote.state = MintQuoteState::Paid;
        quote.amount_paid = Amount::from(10u64);
        localstore
            .add_mint_quote(quote.clone())
            .await
            .expect("add mint quote");

        let mut transaction = sample_transaction(1_700_000_000);
        transaction.quote_id = Some(quote.id);
        transaction.payment_request = Some(quote.request);
        transaction.saga_id = Some(uuid::Uuid::new_v4());
        transaction.status = TransactionStatus::Failed;
        localstore
            .add_transaction(transaction)
            .await
            .expect("add failed transaction");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let transactions =
            cdk_nostr::nwc::NwcRequestHandler::list_transactions(&handler, Default::default())
                .await
                .expect("list transactions");

        assert_eq!(transactions.len(), 1);
        assert_eq!(
            transactions[0].state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Settled)
        );

        let transaction = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: Some(payment_hash_of(TEST_BOLT11).expect("payment hash")),
                invoice: None,
            },
        )
        .await
        .expect("lookup transaction");
        assert_eq!(
            transaction.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Settled)
        );
    }

    #[tokio::test]
    async fn list_transactions_includes_active_mint_quotes_when_unpaid_requested() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");
        let expiry = 9_999_999_999;

        localstore
            .add_mint_quote(MintQuote::new(
                "quote-id".to_string(),
                mint_url,
                PaymentMethod::Known(KnownMethod::Bolt11),
                Some(Amount::from(10u64)),
                CurrencyUnit::Sat,
                TEST_BOLT11.to_string(),
                expiry,
                None,
            ))
            .await
            .expect("add mint quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let payment_hash = payment_hash_of(TEST_BOLT11).expect("payment hash");
        let transactions = cdk_nostr::nwc::NwcRequestHandler::list_transactions(
            &handler,
            ListTransactionsRequest {
                unpaid: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("list transactions");
        assert_eq!(transactions.len(), 1);
        let transaction = &transactions[0];

        assert_eq!(
            transaction.transaction_type,
            Some(TransactionType::Incoming)
        );
        assert_eq!(
            transaction.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Pending)
        );
        assert_eq!(transaction.invoice.as_deref(), Some(TEST_BOLT11));
        assert_eq!(transaction.payment_hash, payment_hash);
        assert_eq!(transaction.amount, 10_000);
        assert_eq!(transaction.fees_paid, 0);
        assert_eq!(transaction.expires_at, Some(Timestamp::from(expiry)));
        assert_eq!(transaction.settled_at, None);
    }

    #[tokio::test]
    async fn list_transactions_includes_active_melt_quotes_without_unpaid_flag() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");
        let expiry = 9_999_999_999;

        localstore
            .add_melt_quote(MeltQuote {
                id: "melt-quote-id".to_string(),
                mint_url: Some(mint_url),
                unit: CurrencyUnit::Sat,
                amount: Amount::from(10u64),
                request: TEST_BOLT11.to_string(),
                fee_reserve: Amount::from(2u64),
                state: MeltQuoteState::Unpaid,
                expiry,
                payment_proof: None,
                estimated_blocks: None,
                fee_index: None,
                payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
                used_by_operation: None,
                version: 0,
            })
            .await
            .expect("add melt quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let payment_hash = payment_hash_of(TEST_BOLT11).expect("payment hash");
        let transactions = cdk_nostr::nwc::NwcRequestHandler::list_transactions(
            &handler,
            ListTransactionsRequest {
                transaction_type: Some(TransactionType::Outgoing),
                ..Default::default()
            },
        )
        .await
        .expect("list transactions");
        assert_eq!(transactions.len(), 1);
        let transaction = &transactions[0];

        assert_eq!(
            transaction.transaction_type,
            Some(TransactionType::Outgoing)
        );
        assert_eq!(
            transaction.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Pending)
        );
        assert_eq!(transaction.invoice.as_deref(), Some(TEST_BOLT11));
        assert_eq!(transaction.payment_hash, payment_hash);
        assert_eq!(transaction.amount, 10_000);
        assert_eq!(transaction.fees_paid, 2_000);
        assert_eq!(transaction.expires_at, Some(Timestamp::from(expiry)));
        assert_eq!(transaction.settled_at, None);
    }

    #[tokio::test]
    async fn lookup_pending_invoice_uses_bolt11_created_at_and_quote_expiry() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");
        let expiry = 9_999_999_999;

        localstore
            .add_mint_quote(MintQuote::new(
                "quote-id".to_string(),
                mint_url,
                PaymentMethod::Known(KnownMethod::Bolt11),
                Some(Amount::from(10u64)),
                CurrencyUnit::Sat,
                TEST_BOLT11.to_string(),
                expiry,
                None,
            ))
            .await
            .expect("add mint quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let payment_hash = payment_hash_of(TEST_BOLT11).expect("payment hash");
        let invoice_created_at = invoice_created_at(TEST_BOLT11).expect("invoice created at");
        let transaction = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: Some(payment_hash),
                invoice: None,
            },
        )
        .await
        .expect("lookup invoice");

        assert_eq!(
            transaction.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Pending)
        );
        assert_eq!(transaction.created_at, invoice_created_at);
        assert_eq!(transaction.expires_at, Some(Timestamp::from(expiry)));
    }

    #[tokio::test]
    async fn lookup_active_melt_quote_returns_pending_outgoing_invoice() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("mint url");
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");
        let expiry = 9_999_999_999;

        localstore
            .add_melt_quote(MeltQuote {
                id: "melt-quote-id".to_string(),
                mint_url: Some(mint_url),
                unit: CurrencyUnit::Sat,
                amount: Amount::from(10u64),
                request: TEST_BOLT11.to_string(),
                fee_reserve: Amount::from(2u64),
                state: MeltQuoteState::Unpaid,
                expiry,
                payment_proof: None,
                estimated_blocks: None,
                fee_index: None,
                payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
                used_by_operation: None,
                version: 0,
            })
            .await
            .expect("add melt quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let payment_hash = payment_hash_of(TEST_BOLT11).expect("payment hash");
        let invoice_created_at = invoice_created_at(TEST_BOLT11).expect("invoice created at");
        let transaction = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: Some(payment_hash.clone()),
                invoice: None,
            },
        )
        .await
        .expect("lookup invoice");

        assert_eq!(
            transaction.transaction_type,
            Some(TransactionType::Outgoing)
        );
        assert_eq!(
            transaction.state,
            Some(cdk_nostr::nwc::nip47::TransactionState::Pending)
        );
        assert_eq!(transaction.invoice.as_deref(), Some(TEST_BOLT11));
        assert_eq!(transaction.payment_hash, payment_hash);
        assert_eq!(transaction.amount, 10_000);
        assert_eq!(transaction.fees_paid, 2_000);
        assert_eq!(transaction.created_at, invoice_created_at);
        assert_eq!(transaction.expires_at, Some(Timestamp::from(expiry)));
        assert_eq!(transaction.settled_at, None);
    }

    #[tokio::test]
    async fn make_invoice_rejects_description_hash() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x24; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::make_invoice(
            &handler,
            MakeInvoiceRequest {
                amount: 1_000,
                description: None,
                description_hash: Some("00".repeat(32)),
                expiry: None,
            },
        )
        .await
        .expect_err("description hash is unsupported");

        assert_eq!(err.code, ErrorCode::Other);
        assert!(err.message.contains("description_hash"));
    }

    #[tokio::test]
    async fn make_invoice_rejects_expiry() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x24; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::make_invoice(
            &handler,
            MakeInvoiceRequest {
                amount: 1_000,
                description: None,
                description_hash: None,
                expiry: Some(60),
            },
        )
        .await
        .expect_err("expiry is unsupported");

        assert_eq!(err.code, ErrorCode::Other);
        assert!(err.message.contains("expiry"));
    }

    #[tokio::test]
    async fn make_invoice_rejects_description_when_mint_does_not_support_it() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let mock_client = Arc::new(MockMintConnector::new());
        mock_client.set_mint_info_response(Ok(MintInfo::new().nuts(Nuts::new().nut04(
            NUT04Settings::new(
                vec![MintMethodSettings {
                    method: PaymentMethod::Known(KnownMethod::Bolt11),
                    unit: CurrencyUnit::Sat,
                    method_name: None,
                    min_amount: Some(Amount::from(1_u64)),
                    max_amount: Some(Amount::from(500_000_u64)),
                    options: Some(crate::nuts::nut04::MintMethodOptions::Bolt11 {
                        description: false,
                    }),
                }],
                false,
            ),
        ))));

        let wallet = crate::wallet::WalletBuilder::new()
            .mint_url(MintUrl::from_str("https://mint.example.com").expect("mint url"))
            .unit(CurrencyUnit::Sat)
            .localstore(localstore)
            .seed([0x42; 64])
            .shared_client(mock_client)
            .build()
            .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::make_invoice(
            &handler,
            MakeInvoiceRequest {
                amount: 1_000,
                description: Some("zap receipt".to_string()),
                description_hash: None,
                expiry: None,
            },
        )
        .await
        .expect_err("invoice descriptions are unsupported");

        assert_eq!(err.code, ErrorCode::Other);
        assert!(err.message.contains("invoice descriptions"));
    }

    #[tokio::test]
    async fn get_info_advertises_supported_methods() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let info = cdk_nostr::nwc::NwcRequestHandler::get_info(&handler)
            .await
            .expect("get_info");

        assert_eq!(info.alias.as_deref(), Some("CDK Cashu Wallet"));
        assert!(!info.methods.is_empty());
        assert!(info.network.as_deref() == Some("mainnet"));
    }

    #[tokio::test]
    async fn get_balance_reports_zero_for_empty_wallet() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let balance = cdk_nostr::nwc::NwcRequestHandler::get_balance(&handler)
            .await
            .expect("get_balance");

        assert_eq!(balance.balance, 0);
    }

    #[tokio::test]
    async fn pay_invoice_rejects_amountless_invoice() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::pay_invoice(
            &handler,
            PayInvoiceRequest {
                id: None,
                invoice: "lnbc1u1p4ydwah".to_string(),
                amount: None,
            },
        )
        .await
        .expect_err("invalid invoice should be rejected");

        assert!(matches!(err.code, ErrorCode::Other));
    }

    #[tokio::test]
    async fn pay_invoice_rejects_amount_mismatch() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::pay_invoice(
            &handler,
            PayInvoiceRequest {
                id: None,
                invoice: TEST_BOLT11.to_string(),
                amount: Some(999_999),
            },
        )
        .await
        .expect_err("amount mismatch should be rejected");

        assert_eq!(err.code, ErrorCode::Other);
        assert!(err.message.contains("does not match"));
    }

    #[tokio::test]
    async fn pay_invoice_rejects_over_max_payment_msat() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), Some(1_000));
        let err = cdk_nostr::nwc::NwcRequestHandler::pay_invoice(
            &handler,
            PayInvoiceRequest {
                id: None,
                invoice: TEST_BOLT11.to_string(),
                amount: None,
            },
        )
        .await
        .expect_err("over-cap payment should be rejected");

        assert_eq!(err.code, ErrorCode::QuotaExceeded);
    }

    #[tokio::test]
    async fn lookup_invoice_returns_not_found_for_unknown_hash() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: Some("00".repeat(32)),
                invoice: None,
            },
        )
        .await
        .expect_err("unknown invoice should return NotFound");

        assert_eq!(err.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn lookup_invoice_ignores_melt_quotes_of_other_mints() {
        // Wallets for different mints can share one database
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore.clone(),
            [0x42; 64],
            None,
        )
        .expect("wallet");

        localstore
            .add_melt_quote(MeltQuote {
                id: "other-mint-melt-quote".to_string(),
                mint_url: Some(MintUrl::from_str("https://other-mint.example.com").expect("url")),
                unit: CurrencyUnit::Sat,
                amount: Amount::from(10u64),
                request: TEST_BOLT11.to_string(),
                fee_reserve: Amount::from(2u64),
                state: MeltQuoteState::Pending,
                expiry: 9_999_999_999,
                payment_proof: None,
                estimated_blocks: None,
                fee_index: None,
                payment_method: PaymentMethod::Known(KnownMethod::Bolt11),
                used_by_operation: None,
                version: 0,
            })
            .await
            .expect("add melt quote");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: Some(payment_hash_of(TEST_BOLT11).expect("payment hash")),
                invoice: None,
            },
        )
        .await
        .expect_err("another mint's payment should not be reported");

        assert_eq!(err.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn lookup_invoice_requires_payment_hash_or_invoice() {
        let localstore = Arc::new(cdk_sqlite::wallet::memory::empty().await.expect("db"));
        let wallet = Wallet::new(
            "https://mint.example.com",
            CurrencyUnit::Sat,
            localstore,
            [0x42; 64],
            None,
        )
        .expect("wallet");

        let handler = WalletNwcHandler::new(Arc::new(wallet), None);
        let err = cdk_nostr::nwc::NwcRequestHandler::lookup_invoice(
            &handler,
            LookupInvoiceRequest {
                payment_hash: None,
                invoice: None,
            },
        )
        .await
        .expect_err("missing hash/invoice should error");

        assert_eq!(err.code, ErrorCode::Other);
        assert!(err.message.contains("required"));
    }
}
