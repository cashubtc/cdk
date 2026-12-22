//! LND Client

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use cashu::util::hex;
use cdk_lnd::client::{self, Client};
use cdk_lnd::lnrpc::payment::PaymentStatus;
use cdk_lnd::lnrpc::{
    ConnectPeerRequest, GetInfoRequest, GetInfoResponse, Invoice, LightningAddress,
    ListChannelsRequest, ListPaymentsRequest, NewAddressRequest, OpenChannelRequest, Payment,
    PaymentHash, WalletBalanceRequest,
};
use cdk_lnd::routerrpc::SendPaymentRequest;
use tokio::sync::Mutex;
use tokio::time::sleep;

use super::types::{Balance, ConnectInfo};
use super::LightningClient;
use crate::ln_regtest::InvoiceStatus;

const PAYMENT_TIMEOUT_SECONDS: i32 = 60;

/// Lnd
#[derive(Clone)]
pub struct LndClient {
    pub address: String,
    pub cert_file: PathBuf,
    pub macaroon_file: PathBuf,
    client: Arc<Mutex<Client>>,
}

impl LndClient {
    /// Create rpc client
    pub async fn new(addr: String, cert_file: PathBuf, macaroon_file: PathBuf) -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }

        let client = client::connect(&addr, &cert_file, &macaroon_file)
            .await
            .map_err(|_err| anyhow!("Could not connect to lnd rpc"))?;

        Ok(LndClient {
            address: addr,
            cert_file,
            macaroon_file,
            client: Arc::new(Mutex::new(client)),
        })
    }

    /// Get node info
    pub async fn get_info(&self) -> Result<GetInfoResponse> {
        let client = &self.client;

        let get_info_request = GetInfoRequest {};

        let info = client
            .lock()
            .await
            .lightning()
            .get_info(get_info_request)
            .await?
            .into_inner();

        Ok(info)
    }

    pub async fn list_channels(&self) -> Result<()> {
        let channels = self
            .client
            .lock()
            .await
            .lightning()
            .list_channels(ListChannelsRequest {
                active_only: false,
                inactive_only: false,
                public_only: false,
                private_only: false,
                peer: vec![],
                ..Default::default()
            })
            .await?
            .into_inner();

        for channel in channels.channels {
            println!("{:?}", channel);
        }

        Ok(())
    }

    pub async fn channels_balance(&self) -> Result<u64> {
        let channels = self
            .client
            .lock()
            .await
            .lightning()
            .list_channels(ListChannelsRequest {
                active_only: false,
                inactive_only: false,
                public_only: false,
                private_only: false,
                peer: vec![],
                ..Default::default()
            })
            .await?
            .into_inner();

        let balance = channels
            .channels
            .iter()
            .map(|c| c.local_balance)
            .sum::<i64>();

        Ok(balance as u64)
    }

    pub async fn wait_channel_active_with_peer_attempts(
        &self,
        peer_id: &str,
        max_checks: u32,
    ) -> Result<()> {
        let peer = hex::decode(peer_id)?;
        let mut count = 0;
        while count < max_checks {
            let channels = self
                .client
                .lock()
                .await
                .lightning()
                .list_channels(ListChannelsRequest {
                    active_only: true,
                    inactive_only: false,
                    public_only: false,
                    private_only: false,
                    peer: peer.clone(),
                    ..Default::default()
                })
                .await?
                .into_inner();

            if !channels.channels.is_empty() {
                tracing::info!("LND channel with peer {peer_id} is active");
                return Ok(());
            }

            tracing::warn!("LND channel with peer {peer_id} is not active yet");
            count += 1;
            sleep(Duration::from_secs(2)).await;
        }

        let channels = self
            .client
            .lock()
            .await
            .lightning()
            .list_channels(ListChannelsRequest {
                active_only: false,
                inactive_only: false,
                public_only: false,
                private_only: false,
                peer,
                ..Default::default()
            })
            .await?
            .into_inner();
        let channel_summary = channels
            .channels
            .iter()
            .map(|channel| {
                format!(
                    "remote_pubkey={} active={} capacity={} local_balance={}",
                    channel.remote_pubkey, channel.active, channel.capacity, channel.local_balance
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        let channel_summary = if channel_summary.is_empty() {
            "none".to_string()
        } else {
            channel_summary
        };

        bail!("Timeout waiting for active LND channel with peer {peer_id}; channels: {channel_summary}")
    }

    pub async fn wait_channel_active_with_peer(&self, peer_id: &str) -> Result<()> {
        self.wait_channel_active_with_peer_attempts(peer_id, 100)
            .await
    }

    pub async fn open_private_channel(
        &self,
        amount_sat: u64,
        peer_id: &str,
        push_amount: Option<u64>,
    ) -> Result<()> {
        self.client
            .lock()
            .await
            .lightning()
            .open_channel_sync(OpenChannelRequest {
                node_pubkey: hex::decode(peer_id)?,
                push_sat: push_amount.unwrap_or_default() as i64,
                local_funding_amount: amount_sat as i64,
                private: true,
                ..Default::default()
            })
            .await?;

        tracing::info!("LND opened private channel");

        Ok(())
    }
}

#[async_trait]
impl LightningClient for LndClient {
    async fn get_connect_info(&self) -> Result<ConnectInfo> {
        let info = self.get_info().await?;
        let uri = info
            .uris
            .first()
            .ok_or_else(|| anyhow!("LND did not report a connect URI"))?;

        let mut parsed =
            parse_uri(uri).ok_or_else(|| anyhow!("Could not parse LND connect URI: {uri}"))?;
        parsed.pubkey = info.identity_pubkey;

        Ok(parsed)
    }

    async fn get_new_onchain_address(&self) -> Result<String> {
        let client = &self.client;

        let new_address_request = NewAddressRequest {
            r#type: 0,
            account: "".to_string(),
        };

        let new_address_response = client
            .lock()
            .await
            .lightning()
            .new_address(new_address_request)
            .await?
            .into_inner();

        Ok(new_address_response.address.to_string())
    }

    async fn connect_peer(&self, pubkey: String, addr: String, port: u16) -> Result<()> {
        let client = &self.client;

        let host = format!("{}:{}", addr, port);

        let lightning_addr = LightningAddress { pubkey, host };

        let connect_peer_request = ConnectPeerRequest {
            addr: Some(lightning_addr),
            perm: false,
            timeout: 60,
        };

        let _connect_peer = client
            .lock()
            .await
            .lightning()
            .connect_peer(connect_peer_request)
            .await?
            .into_inner();

        tracing::info!("LND connected to peer");

        Ok(())
    }

    async fn open_channel(
        &self,
        amount_sat: u64,
        peer_id: &str,
        push_amount: Option<u64>,
    ) -> Result<()> {
        let client = &self.client;

        let open_channel_request = OpenChannelRequest {
            node_pubkey: hex::decode(peer_id)?,
            push_sat: push_amount.unwrap_or_default() as i64,
            local_funding_amount: amount_sat as i64,
            ..Default::default()
        };

        let _connect_peer = client
            .lock()
            .await
            .lightning()
            .open_channel_sync(open_channel_request)
            .await?
            .into_inner();

        tracing::info!("LND opened channel");

        Ok(())
    }

    async fn balance(&self) -> Result<Balance> {
        let client = &self.client;

        let response = client
            .lock()
            .await
            .lightning()
            .wallet_balance(WalletBalanceRequest::default())
            .await?
            .into_inner();

        let ln = self.channels_balance().await?;

        Ok(Balance {
            on_chain_spendable: response.confirmed_balance as u64,
            on_chain_total: response.total_balance as u64,
            ln,
        })
    }

    async fn pay_invoice(&self, bolt11: String) -> Result<String> {
        let pay_req = SendPaymentRequest {
            payment_request: bolt11,
            timeout_seconds: PAYMENT_TIMEOUT_SECONDS,
            fee_limit_msat: i64::MAX,
            no_inflight_updates: true,
            ..Default::default()
        };

        let mut client = self.client.lock().await;
        let mut payment_stream = client.router().send_payment_v2(pay_req).await?.into_inner();

        while let Some(payment) = payment_stream.message().await? {
            match PaymentStatus::try_from(payment.status) {
                Ok(PaymentStatus::InFlight | PaymentStatus::Initiated) => continue,
                Ok(PaymentStatus::Succeeded) => {
                    return Ok(payment.payment_preimage);
                }
                Ok(PaymentStatus::Failed) => {
                    bail!(
                        "Lnd payment failed with failure reason {}",
                        payment.failure_reason
                    );
                }
                #[allow(deprecated)]
                Ok(PaymentStatus::Unknown) => {
                    bail!("Lnd payment status unknown");
                }
                Err(_) => bail!("Lnd payment status unknown: {}", payment.status),
            }
        }

        bail!("Lnd payment stream ended without a terminal payment status")
    }

    async fn create_invoice(&self, amount_sat: Option<u64>) -> Result<String> {
        let value_msat = amount_sat.map(|a| (a * 1_000) as i64).unwrap_or(0);

        let invoice_request = Invoice {
            value_msat,
            ..Default::default()
        };

        let invoice = self
            .client
            .lock()
            .await
            .lightning()
            .add_invoice(invoice_request)
            .await
            .unwrap()
            .into_inner();

        Ok(invoice.payment_request)
    }

    async fn wait_channels_active(&self) -> Result<()> {
        let mut count = 0;
        while count < 100 {
            let pending = self
                .client
                .lock()
                .await
                .lightning()
                .list_channels(ListChannelsRequest {
                    inactive_only: true,
                    active_only: false,
                    public_only: false,
                    private_only: false,
                    peer: vec![],
                    ..Default::default()
                })
                .await?
                .into_inner();

            if pending.channels.is_empty() {
                tracing::info!("All LND channels active");
                return Ok(());
            }

            count += 1;

            sleep(Duration::from_secs(2)).await;
        }

        bail!("Timeout waiting for pending")
    }

    async fn wait_chain_sync(&self) -> Result<()> {
        let mut count = 0;
        while count < 100 {
            let info = self.get_info().await?;

            if info.synced_to_chain {
                tracing::info!("LND completed chain sync");
                return Ok(());
            }
            count += 1;

            sleep(Duration::from_secs(2)).await;
        }

        bail!("Time out exceeded")
    }

    async fn check_incoming_payment_status(&self, payment_hash: &str) -> Result<InvoiceStatus> {
        let invoice_request = PaymentHash {
            r_hash: hex::decode(payment_hash)?,
            ..Default::default()
        };

        let invoice = self
            .client
            .lock()
            .await
            .lightning()
            .lookup_invoice(invoice_request)
            .await
            .unwrap()
            .into_inner();

        match invoice.state {
            // Open
            0 => Ok(InvoiceStatus::Unpaid),
            // Settled
            1 => Ok(InvoiceStatus::Paid),
            // Canceled
            2 => Ok(InvoiceStatus::Unpaid),
            // Accepted
            3 => Ok(InvoiceStatus::Unpaid),
            _ => bail!("Unknown state"),
        }
    }

    async fn check_outgoing_payment_status(&self, payment_hash: &str) -> Result<InvoiceStatus> {
        let invoice_request = ListPaymentsRequest {
            include_incomplete: true,
            index_offset: 0,
            max_payments: 1000,
            reversed: false,
            count_total_payments: false,
            ..Default::default()
        };

        let invoices = self
            .client
            .lock()
            .await
            .lightning()
            .list_payments(invoice_request)
            .await
            .unwrap()
            .into_inner();

        let invoice: Vec<&Payment> = invoices
            .payments
            .iter()
            .filter(|p| p.payment_hash == payment_hash)
            .collect();

        if invoice.len() != 1 {
            bail!("Could not find invoice");
        }

        let invoice = invoice.first().expect("Checked len is one");

        match invoice.status {
            // Open
            0 => Ok(InvoiceStatus::Unpaid),
            // Settled
            1 => Ok(InvoiceStatus::Paid),
            // Canceled
            2 => Ok(InvoiceStatus::Unpaid),
            // Accepted
            3 => Ok(InvoiceStatus::Unpaid),
            _ => bail!("Unknown state"),
        }
    }

    async fn pay_bolt12_offer(&self, _offer: &str, _amount_msats: Option<u64>) -> Result<String> {
        todo!()
    }
}

fn parse_uri(uri: &str) -> Option<ConnectInfo> {
    // Split at the '@' symbol to separate the node_id and the rest (addr and port)
    let parts: Vec<&str> = uri.split('@').collect();

    if parts.len() != 2 {
        return None; // If the format is invalid
    }

    let node_id = parts[0].to_string();
    let address_parts: Vec<&str> = parts[1].split(':').collect();

    if address_parts.len() != 2 {
        return None; // If the address and port format is invalid
    }

    let addr = address_parts[0].to_string();
    let port: u16 = address_parts[1].parse().ok()?; // Parse the port as u16

    Some(ConnectInfo {
        pubkey: node_id,
        address: addr,
        port,
    })
}
