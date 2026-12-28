use std::collections::HashMap;
use std::str::FromStr;

use anyhow::{bail, Result};
use cdk::amount::{amount_for_offer, Amount, MSAT_IN_SAT};
use cdk::mint_url::MintUrl;
use cdk::nuts::nut00::KnownMethod;
use cdk::nuts::{CurrencyUnit, MeltOptions, NUT05Settings, PaymentMethod};
use cdk::wallet::WalletRepository;
use cdk::Bolt11Invoice;
use cdk_common::wallet::WalletKey;
use clap::{Args, ValueEnum};
use lightning::offers::offer::Offer;

use crate::terminal::escape_control;
use crate::utils::{get_number_input, get_or_create_wallet, get_user_input};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PaymentType {
    /// BOLT11 invoice
    Bolt11,
    /// BOLT12 offer
    Bolt12,
    /// Bip353
    Bip353,
    /// Onchain Bitcoin address
    Onchain,
    /// Mint-specific payment method
    Custom(String),
}

impl FromStr for PaymentType {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match PaymentMethod::from_str(value)? {
            PaymentMethod::Known(KnownMethod::Bolt11) => Ok(Self::Bolt11),
            PaymentMethod::Known(KnownMethod::Bolt12) => Ok(Self::Bolt12),
            PaymentMethod::Known(KnownMethod::Onchain) => Ok(Self::Onchain),
            PaymentMethod::Custom(name) if name == "bip353" => Ok(Self::Bip353),
            PaymentMethod::Custom(name) if PaymentMethod::is_valid_custom_method_name(&name) => {
                Ok(Self::Custom(name))
            }
            _ => bail!("Invalid payment method name"),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum BitcoinNetwork {
    /// Bitcoin Mainnet
    Bitcoin,
    /// Testnet
    Testnet,
    /// Signet
    Signet,
    /// Regtest
    Regtest,
}

impl From<BitcoinNetwork> for bitcoin::Network {
    fn from(network: BitcoinNetwork) -> Self {
        match network {
            BitcoinNetwork::Bitcoin => bitcoin::Network::Bitcoin,
            BitcoinNetwork::Testnet => bitcoin::Network::Testnet,
            BitcoinNetwork::Signet => bitcoin::Network::Signet,
            BitcoinNetwork::Regtest => bitcoin::Network::Regtest,
        }
    }
}

#[derive(Args)]
pub struct MeltSubCommand {
    /// Use Multi-Path Payment (split payment across multiple mints, BOLT11 only)
    #[arg(short, long, conflicts_with = "mint_url")]
    mpp: bool,
    /// Mint URL to use for melting
    #[arg(long, conflicts_with = "mpp")]
    mint_url: Option<String>,
    /// Payment method (bolt11, bolt12, bip353, onchain, or a custom method)
    #[arg(long, default_value = "bolt11")]
    method: PaymentType,
    /// Payment request for a custom method (prompted if omitted)
    #[arg(long, conflicts_with_all = ["invoice", "offer", "address", "mpp"])]
    request: Option<String>,
    /// Additional custom payment fields as a JSON object
    #[arg(long, value_parser = parse_extra)]
    extra: Option<serde_json::Map<String, serde_json::Value>>,
    /// BOLT11 invoice to pay (for bolt11 method)
    #[arg(long, conflicts_with_all = ["offer", "address"])]
    invoice: Option<String>,
    /// BOLT12 offer to pay (for bolt12 method)
    #[arg(long, conflicts_with_all = ["invoice", "address"])]
    offer: Option<String>,
    /// BIP353 or onchain address to pay
    #[arg(long, conflicts_with_all = ["invoice", "offer"])]
    address: Option<String>,
    /// Bitcoin network to use for BIP353 (bitcoin, testnet, signet, regtest)
    #[arg(long, default_value = "bitcoin")]
    network: BitcoinNetwork,
    /// Amount in the selected unit for custom methods, or sats for amountless and onchain payments
    #[arg(long)]
    amount: Option<u64>,
    /// MPP split entry in the form <mint_url>=<amount_sats>; repeat for multiple mints
    #[arg(long = "mpp-split", value_name = "MINT_URL=AMOUNT", action = clap::ArgAction::Append, requires = "mpp")]
    mpp_split: Vec<String>,
}

fn parse_extra(value: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    let fields = serde_json::from_str::<serde_json::Map<_, _>>(value)?;
    for key in ["method", "request", "unit", "amount"] {
        if fields.contains_key(key) {
            bail!("--extra cannot override {key}");
        }
    }
    Ok(fields)
}

impl MeltSubCommand {
    fn validate(&self) -> Result<()> {
        if self.mpp && self.method != PaymentType::Bolt11 {
            bail!("MPP is only supported for BOLT11 invoices");
        }
        if matches!(self.method, PaymentType::Custom(_)) {
            if self.invoice.is_some() || self.offer.is_some() || self.address.is_some() {
                bail!("Use --request for custom payment methods");
            }
            if self.amount == Some(0) {
                bail!("Custom melt amount must be greater than zero");
            }
        } else if self.request.is_some() || self.extra.is_some() {
            bail!("--request and --extra are only supported for custom payment methods");
        }
        Ok(())
    }

    fn custom_fields(&self) -> Option<String> {
        // The wallet flattens extra fields into the quote and omits an unset amount.
        let mut fields = self.extra.clone().unwrap_or_default();
        if let Some(amount) = self.amount {
            fields.insert("amount".to_string(), amount.into());
        }
        (!fields.is_empty()).then(|| serde_json::Value::Object(fields).to_string())
    }
}

fn supports_custom_melt(
    settings: &NUT05Settings,
    unit: &CurrencyUnit,
    method: &PaymentMethod,
    amount: Option<Amount>,
) -> bool {
    if settings.disabled {
        return false;
    }
    let Some(limits) = settings.get_settings(unit, method) else {
        return false;
    };
    amount.is_none_or(|amount| {
        limits.min_amount.is_none_or(|min| amount >= min)
            && limits.max_amount.is_none_or(|max| amount <= max)
    })
}

/// Helper function to check if there are enough funds and create appropriate MeltOptions
fn create_melt_options(
    available_funds: u64,
    payment_amount: Option<u64>,
    cli_amount_sat: Option<u64>,
    prompt: &str,
) -> Result<Option<MeltOptions>> {
    match payment_amount {
        Some(amount) => {
            // Payment has a specified amount
            if amount > available_funds {
                bail!("Not enough funds; payment requires {} msats", amount);
            }
            Ok(None) // Use default options
        }
        None => {
            // Payment doesn't have an amount; use CLI amount if supplied, otherwise prompt.
            let user_amount = match cli_amount_sat {
                Some(amount_sat) => amount_sat * MSAT_IN_SAT,
                None => get_number_input::<u64>(prompt)? * MSAT_IN_SAT,
            };

            if user_amount > available_funds {
                bail!("Not enough funds");
            }

            Ok(Some(MeltOptions::new_amountless(user_amount)))
        }
    }
}

fn input_or_prompt(arg: Option<&String>, prompt: &str) -> Result<String> {
    match arg {
        Some(value) => Ok(value.clone()),
        None => get_user_input(prompt),
    }
}

fn parse_mpp_split(entry: &str) -> Result<(MintUrl, Amount)> {
    let (mint, amount) = entry.split_once('=').ok_or_else(|| {
        anyhow::anyhow!("Invalid --mpp-split value '{entry}'. Expected MINT_URL=AMOUNT")
    })?;

    let mint_url = MintUrl::from_str(mint.trim())?;
    let amount_sat: u64 = amount.trim().parse()?;

    if amount_sat == 0 {
        bail!(
            "MPP split amount must be greater than zero for mint {}",
            mint_url
        );
    }

    Ok((mint_url, Amount::from(amount_sat)))
}

fn select_onchain_quote(
    quotes: &[cdk_common::wallet::MeltQuote],
) -> Result<cdk_common::wallet::MeltQuote> {
    if quotes.is_empty() {
        bail!("No onchain melt quotes available");
    }

    if quotes.len() == 1 {
        return Ok(quotes[0].clone());
    }

    println!("\nAvailable onchain melt quotes:");
    for (index, quote) in quotes.iter().enumerate() {
        println!(
            "  {}: amount={} fee={} expiry={} estimated_blocks={}",
            index,
            quote.amount,
            quote.fee_reserve,
            quote.expiry,
            quote.estimated_blocks.unwrap_or_default()
        );
    }

    loop {
        let selection: usize = get_number_input("Enter onchain quote number to use")?;

        if let Some(quote) = quotes.get(selection) {
            return Ok(quote.clone());
        }

        println!("Invalid selection, please try again.");
    }
}

pub async fn pay(
    wallet_repository: &WalletRepository,
    sub_command_args: &MeltSubCommand,
    unit: &CurrencyUnit,
) -> Result<()> {
    sub_command_args.validate()?;

    // Check total balance for the requested unit
    let balances_by_unit = wallet_repository.total_balance().await?;
    let total_balance = balances_by_unit.get(unit).copied().unwrap_or(Amount::ZERO);
    if total_balance == Amount::ZERO {
        bail!("No funds available for unit {}", unit);
    }

    // Handle MPP mode separately
    if sub_command_args.mpp {
        return pay_mpp(wallet_repository, sub_command_args, unit).await;
    }

    // Determine which mint to use for melting
    let selected_mint = if let Some(mint_url) = &sub_command_args.mint_url {
        Some(MintUrl::from_str(mint_url)?)
    } else {
        // Display all mints with their balances for the selected unit and let user select
        let balances_map = wallet_repository.get_balances_for_unit(unit).await?;
        if balances_map.is_empty() {
            bail!("No mints available in the wallet");
        }

        let balances_vec: Vec<(WalletKey, Amount)> = balances_map.into_iter().collect();

        // If only one mint exists, automatically select it
        if balances_vec.len() == 1 {
            Some(balances_vec[0].0.mint_url.clone())
        } else {
            // Display all mints with their balances and let user select
            println!("\nAvailable mints and balances:");
            for (index, (key, balance)) in balances_vec.iter().enumerate() {
                println!(
                    "  {}: {} ({}) - {} {}",
                    index,
                    escape_control(&key.mint_url.to_string()),
                    escape_control(&key.unit.to_string()),
                    balance,
                    unit
                );
            }
            println!("  {}: Any mint (auto-select best)", balances_vec.len());

            let selection = loop {
                let selection: usize =
                    get_number_input("Enter mint number to melt from (or select Any)")?;

                if selection == balances_vec.len() {
                    break None; // "Any" option selected
                }

                if let Some((key, _)) = balances_vec.get(selection) {
                    break Some(key.mint_url.clone());
                }

                println!("Invalid selection, please try again.");
            };

            selection
        }
    };

    let available_msat = || u64::from(total_balance) * MSAT_IN_SAT;

    // Process payment based on payment method using individual wallets
    match &sub_command_args.method {
        PaymentType::Bolt11 => {
            // Process BOLT11 payment
            let bolt11_str =
                input_or_prompt(sub_command_args.invoice.as_ref(), "Enter bolt11 invoice")?;
            let bolt11 = Bolt11Invoice::from_str(&bolt11_str)?;

            // Determine payment amount and options
            let prompt = format!(
                "Enter the amount you would like to pay in {} for this amountless invoice.",
                unit
            );
            let options = create_melt_options(
                available_msat(),
                bolt11.amount_milli_satoshis(),
                sub_command_args.amount,
                &prompt,
            )?;

            // Get or select a mint with sufficient balance
            let mint_url = if let Some(specific_mint) = selected_mint {
                specific_mint
            } else {
                // Auto-select the first mint with sufficient balance
                let balances = wallet_repository.get_balances_for_unit(unit).await?;
                let required_amount = options
                    .map(|options| options.amount_msat().into())
                    .or_else(|| bolt11.amount_milli_satoshis())
                    .map(|amount| {
                        Amount::new(amount, CurrencyUnit::Msat)
                            .convert_to_ceil(unit)
                            .map(Into::into)
                    })
                    .transpose()?
                    .unwrap_or(Amount::ZERO);

                balances
                    .into_iter()
                    .find(|(key, balance)| &key.unit == unit && *balance >= required_amount)
                    .map(|(key, _)| key.mint_url)
                    .ok_or_else(|| anyhow::anyhow!("No mint with sufficient balance"))?
            };

            let wallet = get_or_create_wallet(wallet_repository, &mint_url, unit).await?;

            // Get melt quote
            let quote = wallet
                .melt_quote(
                    PaymentMethod::Known(KnownMethod::Bolt11),
                    bolt11_str.clone(),
                    options,
                    None,
                )
                .await?;

            println!("Melt quote created:");
            println!("  Quote ID: {}", escape_control(&quote.id));
            println!("  Amount: {}", quote.amount);
            println!("  Fee Reserve: {}", quote.fee_reserve);

            // Execute the melt
            let melted = wallet
                .prepare_melt(&quote.id, HashMap::new())
                .await?
                .confirm()
                .await?;

            println!(
                "Payment successful: state={}, amount={}, fee_paid={}",
                melted.state(),
                melted.amount(),
                melted.fee_paid()
            );
            if let Some(preimage) = melted.payment_proof() {
                println!("Payment preimage: {}", escape_control(preimage));
            }
        }
        PaymentType::Bolt12 => {
            // Process BOLT12 payment (offer)
            let offer_str = input_or_prompt(sub_command_args.offer.as_ref(), "Enter BOLT12 offer")?;
            let offer = Offer::from_str(&offer_str)
                .map_err(|e| anyhow::anyhow!("Invalid BOLT12 offer: {:?}", e))?;

            // Determine if offer has an amount
            let prompt = format!(
                "Enter the amount you would like to pay in {} for this amountless offer:",
                unit
            );
            let amount_msat = match amount_for_offer(&offer, &CurrencyUnit::Msat) {
                Ok(amount) => Some(u64::from(amount)),
                Err(_) => None,
            };

            let options = create_melt_options(
                available_msat(),
                amount_msat,
                sub_command_args.amount,
                &prompt,
            )?;

            // Get wallet for BOLT12 using the selected mint
            let mint_url = if let Some(specific_mint) = selected_mint {
                specific_mint
            } else {
                // User selected "Any" - just pick the first mint with any balance
                let balances = wallet_repository.get_balances_for_unit(unit).await?;

                balances
                    .into_iter()
                    .find(|(_, balance)| *balance > Amount::ZERO)
                    .map(|(key, _)| key.mint_url)
                    .ok_or_else(|| anyhow::anyhow!("No mint available for BOLT12 payment"))?
            };

            let wallet = get_or_create_wallet(wallet_repository, &mint_url, unit).await?;

            // Get melt quote for BOLT12
            let quote = wallet
                .melt_quote(
                    PaymentMethod::Known(KnownMethod::Bolt12),
                    offer_str,
                    options,
                    None,
                )
                .await?;

            execute_melt(&wallet, &quote).await?;
        }
        PaymentType::Custom(name) => {
            let method = PaymentMethod::Custom(name.clone());
            let amount = sub_command_args.amount.map(Amount::from);
            let minimum = amount.unwrap_or(Amount::from(1));
            let candidates = wallet_repository.get_balances_for_unit(unit).await?;
            let mut selected = None;
            for (key, balance) in candidates {
                if balance < minimum
                    || selected_mint
                        .as_ref()
                        .is_some_and(|url| url != &key.mint_url)
                {
                    continue;
                }
                let wallet = wallet_repository.get_wallet(&key.mint_url, unit).await?;
                let info = match wallet.load_mint_info().await {
                    Ok(info) => info,
                    Err(err) if selected_mint.is_some() => return Err(err.into()),
                    Err(err) => {
                        tracing::warn!("Skipping unavailable mint: {err}");
                        continue;
                    }
                };
                if supports_custom_melt(&info.nuts.nut05, unit, &method, amount) {
                    selected = Some(wallet);
                    break;
                }
            }
            let wallet = selected.ok_or_else(|| {
                anyhow::anyhow!("No funded mint supports this {method} payment in {unit}")
            })?;
            let request =
                input_or_prompt(sub_command_args.request.as_ref(), "Enter payment request")?;
            if request.trim().is_empty() {
                bail!("Payment request cannot be empty");
            }

            let quote = wallet
                .melt_quote(method, request, None, sub_command_args.custom_fields())
                .await?;
            if amount.is_some_and(|amount| quote.amount != amount) {
                bail!("Quoted amount {} does not match --amount", quote.amount);
            }
            execute_melt(&wallet, &quote).await?;
        }
        PaymentType::Bip353 => {
            let bip353_addr =
                input_or_prompt(sub_command_args.address.as_ref(), "Enter Bip353 address")?;

            let prompt = format!(
                "Enter the amount you would like to pay in {} for this amountless offer:",
                unit
            );
            // BIP353 payments are always amountless for now
            let options =
                create_melt_options(available_msat(), None, sub_command_args.amount, &prompt)?;

            // Get wallet for BIP353 using the selected mint
            let mint_url = if let Some(specific_mint) = selected_mint {
                specific_mint
            } else {
                // User selected "Any" - just pick the first mint with any balance
                let balances = wallet_repository.get_balances_for_unit(unit).await?;

                balances
                    .into_iter()
                    .find(|(_, balance)| *balance > Amount::ZERO)
                    .map(|(key, _)| key.mint_url)
                    .ok_or_else(|| anyhow::anyhow!("No mint available for BIP353 payment"))?
            };

            let wallet = get_or_create_wallet(wallet_repository, &mint_url, unit).await?;

            // Get melt quote for BIP353 address (internally resolves and gets BOLT12 quote)
            let quote = wallet
                .melt_bip353_quote(
                    &bip353_addr,
                    options.expect("Amount is required").amount_msat(),
                    sub_command_args.network.into(),
                )
                .await?;

            execute_melt(&wallet, &quote).await?;
        }
        PaymentType::Onchain => {
            let onchain_address =
                input_or_prompt(sub_command_args.address.as_ref(), "Enter onchain address")?;

            let amount_sat = match sub_command_args.amount {
                Some(amount_sat) if amount_sat > 0 => amount_sat,
                Some(_) => bail!("Onchain melt amount must be greater than zero"),
                None => get_number_input::<u64>("Enter the amount you would like to melt in sats")?,
            };

            let melt_amount = Amount::from(amount_sat);

            // Get wallet for onchain using the selected mint
            let mint_url = if let Some(specific_mint) = selected_mint {
                specific_mint
            } else {
                let balances = wallet_repository.get_balances_for_unit(unit).await?;

                balances
                    .into_iter()
                    .find(|(_, balance)| *balance >= melt_amount)
                    .map(|(key, _)| key.mint_url)
                    .ok_or_else(|| {
                        anyhow::anyhow!("No mint with sufficient balance for onchain melt")
                    })?
            };

            let wallet = get_or_create_wallet(wallet_repository, &mint_url, unit).await?;

            let quote_options = wallet
                .quote_onchain_melt_options(&onchain_address, melt_amount, None)
                .await?;

            let selected_quote = select_onchain_quote(&quote_options)?;
            let quote = wallet.select_onchain_melt_quote(selected_quote).await?;

            println!("Melt quote selected:");
            println!("  Quote ID: {}", escape_control(&quote.id));
            println!("  Amount: {}", quote.amount);
            println!("  Fee Reserve: {}", quote.fee_reserve);
            println!("  Expiry: {}", quote.expiry);
            if let Some(estimated_blocks) = quote.estimated_blocks {
                println!("  Estimated Blocks: {}", estimated_blocks);
            }

            let melted = wallet
                .prepare_melt(&quote.id, HashMap::new())
                .await?
                .confirm()
                .await?;

            println!(
                "Payment successful: state={}, amount={}, fee_paid={}",
                melted.state(),
                melted.amount(),
                melted.fee_paid()
            );
            if let Some(payment_proof) = melted.payment_proof() {
                println!("Payment proof: {}", escape_control(payment_proof));
            }
        }
    }

    Ok(())
}

async fn execute_melt(wallet: &cdk::Wallet, quote: &cdk_common::wallet::MeltQuote) -> Result<()> {
    // Display quote info
    println!("Melt quote created:");
    println!("  Quote ID: {}", escape_control(&quote.id));
    println!("  Amount: {}", quote.amount);
    println!("  Fee Reserve: {}", quote.fee_reserve);
    println!("  State: {}", quote.state);
    println!("  Expiry: {}", quote.expiry);

    // Execute the melt
    let melted = wallet
        .prepare_melt(&quote.id, HashMap::new())
        .await?
        .confirm()
        .await?;
    println!(
        "Payment successful: Paid {} with fee {}",
        melted.amount(),
        melted.fee_paid()
    );
    if let Some(proof) = melted.payment_proof() {
        let label = match quote.payment_method {
            PaymentMethod::Custom(_) => "Payment proof",
            PaymentMethod::Known(_) => "Payment preimage",
        };
        println!("{label}: {}", escape_control(proof));
    }
    Ok(())
}

/// Handle Multi-Path Payment (MPP) - split a BOLT11 payment across multiple mints
async fn pay_mpp(
    wallet_repository: &WalletRepository,
    sub_command_args: &MeltSubCommand,
    unit: &CurrencyUnit,
) -> Result<()> {
    let bolt11_str = input_or_prompt(sub_command_args.invoice.as_ref(), "Enter bolt11 invoice")?;
    // Validate invoice format
    let _bolt11 = Bolt11Invoice::from_str(&bolt11_str)?;

    // Show available mints and balances for the selected unit
    let balances = wallet_repository.get_balances_for_unit(unit).await?;
    let balances_vec: Vec<(WalletKey, Amount)> = balances.into_iter().collect();

    // Collect mint selections and amounts from CLI when provided, otherwise prompt interactively.
    let mint_amounts: Vec<(MintUrl, Amount)> = if sub_command_args.mpp_split.is_empty() {
        println!("\nAvailable mints and balances:");
        for (i, (key, balance)) in balances_vec.iter().enumerate() {
            println!(
                "  {}: {} ({}) - {} {}",
                i,
                escape_control(&key.mint_url.to_string()),
                escape_control(&key.unit.to_string()),
                balance,
                unit
            );
        }

        let mut selected = Vec::new();
        loop {
            let mint_input = get_user_input("Enter mint number to use (or 'done' to finish)")?;

            if mint_input.to_lowercase() == "done" || mint_input.is_empty() {
                break;
            }

            let mint_index: usize = mint_input.parse()?;
            let (key, _) = balances_vec
                .get(mint_index)
                .ok_or_else(|| anyhow::anyhow!("Invalid mint index"))?;

            let amount: u64 =
                get_number_input(&format!("Enter amount to use from this mint ({})", unit))?;
            selected.push((key.mint_url.clone(), Amount::from(amount)));
        }

        selected
    } else {
        let mut selected = Vec::new();
        for split in &sub_command_args.mpp_split {
            selected.push(parse_mpp_split(split)?);
        }
        selected
    };

    if mint_amounts.is_empty() {
        bail!("No mints selected for MPP payment");
    }

    for (mint_url, amount) in &mint_amounts {
        if !wallet_repository.has_wallet(mint_url, unit).await {
            bail!(
                "MPP split mint {} is not in the wallet for unit {}",
                mint_url,
                unit
            );
        }

        let key = WalletKey::new(mint_url.clone(), unit.clone());
        let mint_balance = balances_vec
            .iter()
            .find(|(wallet_key, _)| *wallet_key == key)
            .map(|(_, balance)| *balance)
            .unwrap_or(Amount::ZERO);

        if *amount > mint_balance {
            bail!(
                "MPP split exceeds balance for mint {}. Available: {} {}, requested: {} {}",
                mint_url,
                mint_balance,
                unit,
                amount,
                unit
            );
        }
    }

    // Get quotes from each mint with MPP options
    println!("\nGetting melt quotes...");
    let mut quotes = Vec::new();
    for (mint_url, amount) in &mint_amounts {
        let wallet = get_or_create_wallet(wallet_repository, mint_url, unit).await?;

        // Convert amount to millisats for MPP
        let amount_msat = u64::from(*amount) * MSAT_IN_SAT;
        let options = Some(MeltOptions::new_mpp(amount_msat));

        let quote = wallet
            .melt_quote(
                PaymentMethod::Known(KnownMethod::Bolt11),
                bolt11_str.clone(),
                options,
                None,
            )
            .await?;

        println!(
            "  {} - Quote ID: {}",
            escape_control(&mint_url.to_string()),
            escape_control(&quote.id)
        );
        println!("    Amount: {}, Fee: {}", quote.amount, quote.fee_reserve);
        quotes.push((mint_url.clone(), wallet, quote));
    }

    // Execute all melts
    println!("\nExecuting MPP payment...");
    let mut total_paid = Amount::ZERO;
    let mut total_fees = Amount::ZERO;

    for (mint_url, wallet, quote) in quotes {
        let melted = wallet
            .prepare_melt(&quote.id, HashMap::new())
            .await?
            .confirm()
            .await?;

        println!(
            "  {} - Paid: {}, Fee: {}",
            escape_control(&mint_url.to_string()),
            melted.amount(),
            melted.fee_paid()
        );
        total_paid += melted.amount();
        total_fees += melted.fee_paid();

        if let Some(preimage) = melted.payment_proof() {
            println!("    Preimage: {}", escape_control(preimage));
        }
    }

    println!(
        "\nTotal paid: {} {}",
        total_paid,
        escape_control(&unit.to_string())
    );
    println!(
        "Total fees: {} {}",
        total_fees,
        escape_control(&unit.to_string())
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use serde_json::json;

    use super::*;
    use crate::{Cli, Commands};

    fn parse(args: &[&str]) -> Result<MeltSubCommand> {
        let cli = Cli::try_parse_from(
            ["cdk-cli", "--unit", "ora", "melt"]
                .into_iter()
                .chain(args.iter().copied()),
        )?;
        let Commands::Melt(command) = cli.command else {
            panic!("expected melt command");
        };
        command.validate()?;
        Ok(command)
    }

    #[test]
    fn custom_melt_can_prompt_for_request() {
        let args = parse(&["--method", "branch"]).unwrap();
        assert_eq!(args.method, PaymentType::Custom("branch".to_string()));
        assert!(args.request.is_none());
        assert!(args.custom_fields().is_none());
    }

    #[test]
    fn custom_melt_preserves_request_and_unit_amount() {
        let args = parse(&[
            "--method",
            "branch",
            "--request",
            "Branch:ABC",
            "--amount",
            "42",
            "--extra",
            r#"{"reference":"order"}"#,
        ])
        .unwrap();
        assert_eq!(args.request.as_deref(), Some("Branch:ABC"));
        let fields: serde_json::Value =
            serde_json::from_str(&args.custom_fields().unwrap()).unwrap();
        assert_eq!(fields, json!({"amount":42,"reference":"order"}));
    }

    #[test]
    fn custom_melt_respects_inclusive_limits() {
        let settings: NUT05Settings = serde_json::from_value(json!({
            "disabled": false,
            "methods": [{"method": "branch", "unit": "ora", "min_amount": 50, "max_amount": 100}]
        }))
        .unwrap();
        let unit = CurrencyUnit::custom("ora");
        let method = PaymentMethod::Custom("branch".to_string());
        let accepts = |amount: Option<u64>| {
            supports_custom_melt(&settings, &unit, &method, amount.map(Amount::from))
        };
        assert!(!accepts(Some(49)));
        assert!(accepts(Some(50)));
        assert!(accepts(Some(100)));
        assert!(!accepts(Some(101)));
        assert!(accepts(None));
    }

    #[test]
    fn custom_melt_rejects_incompatible_arguments() {
        assert!(parse(&["--method", "branch", "--mpp"]).is_err());
        assert!(parse(&["--method", "branch", "--invoice", "inv"]).is_err());
        assert!(parse(&["--method", "branch", "--amount", "0"]).is_err());
        assert!(parse_extra("[]").is_err());
        for key in ["method", "unit", "amount", "request"] {
            assert!(parse_extra(&json!({(key): 1}).to_string()).is_err());
        }
    }

    #[test]
    fn built_in_methods_reject_custom_inputs() {
        assert_eq!(parse(&[]).unwrap().method, PaymentType::Bolt11);
        assert!(parse(&["--request", "req"]).is_err());
        assert!(parse(&["--method", "bip353", "--extra", "{}"]).is_err());
    }
}
