use std::collections::HashSet;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{anyhow, Result};
use cdk::nuts::nut10::nutroot::ShrincsSecretKey;
use cdk::nuts::nut18::{PaymentRequest, PaymentRequestLock};
use cdk::nuts::{CurrencyUnit, SecretKey};
use cdk::util::unix_time;
use cdk::wallet::{ReceiveOptions, WalletRepository};
use cdk::Amount;
use clap::Args;
use nostr::prelude::{
    nip04, Filter, Keys, Kind, PublicKey, SecretKey as NostrSecretKey, Timestamp,
};
use nostr_sdk::prelude::{Client, RelayCapabilities, SignerAuthenticator};

use crate::nostr_storage;
use crate::terminal::escape_control;
use crate::utils::get_or_create_wallet;

#[derive(Args)]
pub struct ReceiveSubCommand {
    /// Cashu Token
    token: Option<String>,
    /// Signing Key
    #[arg(short, long, action = clap::ArgAction::Append)]
    signing_key: Vec<String>,
    /// SHRINCS secret key (82-byte hex) for NUT-XX (leaf version 0x01) script paths
    #[arg(long, action = clap::ArgAction::Append)]
    shrincs_signing_key: Vec<String>,
    /// Nostr key
    #[arg(short, long)]
    nostr_key: Option<String>,
    /// Nostr relay
    #[arg(short, long, action = clap::ArgAction::Append)]
    relay: Vec<String>,
    /// Unix time to query nostr from
    #[arg(long)]
    since: Option<u64>,
    /// Preimage
    #[arg(short, long,  action = clap::ArgAction::Append)]
    preimage: Vec<String>,
    /// Allow receiving from untrusted mints (mints not already in the wallet)
    #[arg(long, default_value = "false")]
    allow_untrusted: bool,
    /// Original CREQ-A or CREQ-B request; received proofs must carry its lock
    #[arg(long)]
    payment_request: Option<String>,
}

pub async fn receive(
    wallet_repository: &WalletRepository,
    sub_command_args: &ReceiveSubCommand,
    work_dir: &Path,
    unit: &CurrencyUnit,
) -> Result<()> {
    let mut signing_keys = Vec::new();
    let lock = sub_command_args
        .payment_request
        .as_deref()
        .map(PaymentRequest::from_str)
        .transpose()?
        .map(|request| PaymentRequestLock::from(&request));

    if !sub_command_args.signing_key.is_empty() {
        let mut s_keys: Vec<SecretKey> = sub_command_args
            .signing_key
            .iter()
            .map(|s| {
                if s.starts_with("nsec") {
                    let nostr_key = NostrSecretKey::from_str(s).expect("Invalid secret key");

                    SecretKey::from_str(&nostr_key.to_secret_hex())
                } else {
                    SecretKey::from_str(s)
                }
            })
            .collect::<Result<Vec<SecretKey>, _>>()?;
        signing_keys.append(&mut s_keys);
    }

    let shrincs_signing_keys: Vec<ShrincsSecretKey> = sub_command_args
        .shrincs_signing_key
        .iter()
        .map(|s| ShrincsSecretKey::from_str(s))
        .collect::<Result<Vec<_>, _>>()?;

    let amount = match &sub_command_args.token {
        Some(token_str) => {
            let receive_options = ReceiveOptions {
                signing_keys: signing_keys.clone(),
                shrincs_signing_keys: shrincs_signing_keys.clone(),
                preimages: sub_command_args.preimage.clone(),
                payment_request_lock: lock.clone(),
                v3_script_path: !shrincs_signing_keys.is_empty(),
                ..Default::default()
            };
            receive_token(
                wallet_repository,
                token_str,
                receive_options,
                sub_command_args.allow_untrusted,
                unit,
            )
            .await?
        }
        None => {
            //wallet.add_p2pk_signing_key(nostr_signing_key).await;
            let nostr_key = match sub_command_args.nostr_key.as_ref() {
                Some(nostr_key) => {
                    let secret_key = NostrSecretKey::from_str(nostr_key)?;
                    let secret_key = SecretKey::from_str(&secret_key.to_secret_hex())?;
                    Some(secret_key)
                }
                None => None,
            };

            let nostr_key =
                nostr_key.ok_or(anyhow!("Nostr key required if token is not provided"))?;

            signing_keys.push(nostr_key.clone());

            let relays = sub_command_args.relay.clone();
            let since =
                nostr_storage::get_nostr_last_checked(work_dir, &nostr_key.public_key()).await?;

            let tokens = nostr_receive(relays, nostr_key.clone(), since).await?;

            // Store the current time as last checked
            nostr_storage::store_nostr_last_checked(
                work_dir,
                &nostr_key.public_key(),
                unix_time() as u32,
            )
            .await?;

            let mut total_amount = Amount::ZERO;
            for token_str in &tokens {
                let receive_options = ReceiveOptions {
                    signing_keys: signing_keys.clone(),
                    shrincs_signing_keys: shrincs_signing_keys.clone(),
                    preimages: sub_command_args.preimage.clone(),
                    payment_request_lock: lock.clone(),
                    v3_script_path: !shrincs_signing_keys.is_empty(),
                    ..Default::default()
                };
                match receive_token(
                    wallet_repository,
                    token_str,
                    receive_options,
                    sub_command_args.allow_untrusted,
                    unit,
                )
                .await
                {
                    Ok(amount) => {
                        total_amount += amount;
                    }
                    Err(err) => {
                        // Errors may embed mint-controlled data such as error
                        // bodies or token mint URLs; escape before printing.
                        println!("{}", escape_control(&format!("{err:#}")));
                    }
                }
            }

            total_amount
        }
    };

    println!("Received: {amount}");

    Ok(())
}

async fn receive_token(
    wallet_repository: &WalletRepository,
    token_str: &str,
    receive_options: ReceiveOptions,
    allow_untrusted: bool,
    unit: &CurrencyUnit,
) -> Result<Amount> {
    let token = cdk::wallet::decode_received_token(token_str).await?;

    let mint_url = token.mint_url()?;

    // Check if the mint is already trusted
    let is_trusted = wallet_repository.has_mint(&mint_url).await;

    // If mint is not trusted and we don't allow untrusted, error out
    if !is_trusted && !allow_untrusted {
        // The mint URL comes from the received token and may be
        // attacker-controlled; escape it before it reaches the terminal.
        return Err(anyhow!(
            "Mint {} is not trusted. Use --allow-untrusted to receive from untrusted mints.",
            escape_control(&mint_url.to_string())
        ));
    }

    // Get or create wallet for the token's mint
    let wallet = get_or_create_wallet(wallet_repository, &mint_url, unit).await?;

    let received = wallet.receive(token_str, receive_options).await?;
    Ok(received)
}

/// Receive tokens sent to nostr pubkey via dm
async fn nostr_receive(
    relays: Vec<String>,
    nostr_signing_key: SecretKey,
    since: Option<u32>,
) -> Result<HashSet<String>> {
    let verifying_key = nostr_signing_key.public_key();

    let x_only_pubkey = verifying_key.x_only_public_key();

    let nostr_pubkey = PublicKey::from_hex(&x_only_pubkey.to_string())?;

    let since = since.map(|s| Timestamp::from(s as u64));

    let filter = match since {
        Some(since) => Filter::new()
            .pubkey(nostr_pubkey)
            .kind(Kind::EncryptedDirectMessage)
            .since(since),
        None => Filter::new()
            .pubkey(nostr_pubkey)
            .kind(Kind::EncryptedDirectMessage),
    };

    let keys = Keys::from_str(&(nostr_signing_key).to_secret_hex())?;
    let client = Client::builder()
        .authenticator(SignerAuthenticator::new(keys.clone()))
        .build();

    for relay in &relays {
        client
            .add_relay(relay)
            .capabilities(RelayCapabilities::READ)
            .await?;
    }

    client.connect().await;

    let events = client
        .fetch_events(filter)
        .timeout(Duration::from_secs(30))
        .await?;

    let mut tokens: HashSet<String> = HashSet::new();

    for event in events {
        if event.kind == Kind::EncryptedDirectMessage {
            if let Ok(msg) = nip04::decrypt(keys.secret_key(), &event.pubkey, event.content) {
                if let Some(token) = cdk::wallet::util::token_from_text(&msg) {
                    tokens.insert(token.to_string());
                }
            } else {
                tracing::error!("Impossible to decrypt direct message");
            }
        }
    }

    Ok(tokens)
}
