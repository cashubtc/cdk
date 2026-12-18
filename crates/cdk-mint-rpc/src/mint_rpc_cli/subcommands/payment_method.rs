use anyhow::Result;
use cdk_common::terminal::escape_control;
use clap::Args;
use tonic::transport::Channel;
use tonic::Request;

use crate::payment_method::payment_method_service_client::PaymentMethodServiceClient;
use crate::payment_method::{
    BackendKind, BackendNetwork, Bolt11MeltMethodOptions, Bolt11MintMethodOptions,
    ListPaymentBackendsRequest, UpdateDisabledRequest, UpdateMeltMethodRequest,
    UpdateMintMethodRequest,
};

/// Command to update the settings of a mint (NUT-04) payment method
///
/// NUT-04 defines how tokens are minted in exchange for external payments. This command
/// allows configuring the available token units, payment methods, amounts, and other settings
/// for the minting process.
#[derive(Args, Debug)]
pub struct UpdateMintMethodCommand {
    /// The token unit type (e.g., "sat")
    #[arg(short, long)]
    #[arg(default_value = "sat")]
    unit: String,
    /// The payment method for minting (e.g., "bolt11" for Lightning payments)
    #[arg(short, long)]
    #[arg(default_value = "bolt11")]
    method: String,
    /// The minimum amount that can be minted in a single transaction
    #[arg(long)]
    min_amount: Option<u64>,
    /// The maximum amount that can be minted in a single transaction
    #[arg(long)]
    max_amount: Option<u64>,
    /// Human-readable name for this payment method
    #[arg(long)]
    method_name: Option<String>,
    /// Whether the mint should include description fields in Lightning invoices
    #[arg(long)]
    description: Option<bool>,
}

/// Executes the update_mint_method command against the mint server
///
/// This function sends an RPC request to update the settings of one of the mint's
/// NUT-04 payment methods.
///
/// # Arguments
/// * `client` - The RPC client used to communicate with the mint
/// * `sub_command_args` - The NUT-04 configuration parameters to update
pub async fn update_mint_method(
    client: &mut PaymentMethodServiceClient<Channel>,
    sub_command_args: &UpdateMintMethodCommand,
) -> Result<()> {
    // Create options if description is set
    let options = sub_command_args
        .description
        .map(|description| Bolt11MintMethodOptions { description });

    let response = client
        .update_mint_method(Request::new(UpdateMintMethodRequest {
            method: sub_command_args.method.clone(),
            unit: sub_command_args.unit.clone(),
            min_amount: sub_command_args.min_amount,
            max_amount: sub_command_args.max_amount,
            options,
            method_name: sub_command_args.method_name.clone(),
        }))
        .await?
        .into_inner();

    println!("Mint method settings:");
    println!("  Unit: {}", response.unit);
    println!("  Method: {}", response.method);
    println!(
        "  Min amount: {}",
        response
            .min_amount
            .map_or("none".to_string(), |a| a.to_string())
    );
    println!(
        "  Max amount: {}",
        response
            .max_amount
            .map_or("none".to_string(), |a| a.to_string())
    );
    println!(
        "  Method name: {}",
        response.method_name.unwrap_or_else(|| "none".to_string())
    );
    if let Some(options) = response.options {
        println!("  Bolt11 description: {}", options.description);
    }

    Ok(())
}

/// Command to update the settings of a melt (NUT-05) payment method
///
/// NUT-05 defines how tokens are melted (redeemed) for external payments. This command
/// allows configuring the available token units, payment methods, amounts, and other settings
/// for the melting process.
#[derive(Args, Debug)]
pub struct UpdateMeltMethodCommand {
    /// The token unit type (e.g., "sat")
    #[arg(short, long)]
    #[arg(default_value = "sat")]
    unit: String,
    /// The payment method for melting (e.g., "bolt11" for Lightning payments)
    #[arg(short, long)]
    #[arg(default_value = "bolt11")]
    method: String,
    /// The minimum amount that can be melted in a single transaction
    #[arg(long)]
    min_amount: Option<u64>,
    /// The maximum amount that can be melted in a single transaction
    #[arg(long)]
    max_amount: Option<u64>,
    /// Human-readable name for this payment method
    #[arg(long)]
    method_name: Option<String>,
    /// Whether the mint supports paying amountless Lightning invoices
    #[arg(long)]
    amountless: Option<bool>,
}

/// Executes the update_melt_method command against the mint server
///
/// This function sends an RPC request to update the settings of one of the mint's
/// NUT-05 payment methods.
///
/// # Arguments
/// * `client` - The RPC client used to communicate with the mint
/// * `sub_command_args` - The NUT-05 configuration parameters to update
pub async fn update_melt_method(
    client: &mut PaymentMethodServiceClient<Channel>,
    sub_command_args: &UpdateMeltMethodCommand,
) -> Result<()> {
    // Create options if amountless is set
    let options = sub_command_args
        .amountless
        .map(|amountless| Bolt11MeltMethodOptions { amountless });

    let response = client
        .update_melt_method(Request::new(UpdateMeltMethodRequest {
            method: sub_command_args.method.clone(),
            unit: sub_command_args.unit.clone(),
            min_amount: sub_command_args.min_amount,
            max_amount: sub_command_args.max_amount,
            options,
            method_name: sub_command_args.method_name.clone(),
        }))
        .await?
        .into_inner();

    println!("Melt method settings:");
    println!("  Unit: {}", response.unit);
    println!("  Method: {}", response.method);
    println!(
        "  Min amount: {}",
        response
            .min_amount
            .map_or("none".to_string(), |a| a.to_string())
    );
    println!(
        "  Max amount: {}",
        response
            .max_amount
            .map_or("none".to_string(), |a| a.to_string())
    );
    println!(
        "  Method name: {}",
        response.method_name.unwrap_or_else(|| "none".to_string())
    );
    if let Some(options) = response.options {
        println!("  Bolt11 amountless: {}", options.amountless);
    }

    Ok(())
}

/// Command to enable or disable minting and melting for the whole mint
///
/// Flags that are not given keep their current value.
#[derive(Args, Debug)]
pub struct UpdateDisabledCommand {
    /// Whether minting is disabled (true) or enabled (false) for every unit and method
    #[arg(long)]
    mint_disabled: Option<bool>,
    /// Whether melting is disabled (true) or enabled (false) for every unit and method
    #[arg(long)]
    melt_disabled: Option<bool>,
}

/// Executes the update_disabled command against the mint server
///
/// This function sends an RPC request to enable or disable minting and melting
/// for the whole mint, keeping the current value of any flag that is not given.
///
/// # Arguments
/// * `client` - The RPC client used to communicate with the mint
/// * `sub_command_args` - The disabled flags to set
pub async fn update_disabled(
    client: &mut PaymentMethodServiceClient<Channel>,
    sub_command_args: &UpdateDisabledCommand,
) -> Result<()> {
    let response = client
        .update_disabled(Request::new(UpdateDisabledRequest {
            mint_disabled: sub_command_args.mint_disabled,
            melt_disabled: sub_command_args.melt_disabled,
        }))
        .await?
        .into_inner();

    println!("Minting disabled: {}", response.mint_disabled);
    println!("Melting disabled: {}", response.melt_disabled);

    Ok(())
}

/// Prints each payment backend of the mint, what it reports about itself, and the units and
/// methods it serves.
pub async fn list_payment_backends(client: &mut PaymentMethodServiceClient<Channel>) -> Result<()> {
    let response = client
        .list_payment_backends(Request::new(ListPaymentBackendsRequest {}))
        .await?
        .into_inner();

    for (index, backend) in response.backends.iter().enumerate() {
        println!("backend {}", index + 1);
        let kind = backend.kind();
        let network = backend.network();
        let details = [
            (
                "kind",
                (kind != BackendKind::Unspecified)
                    .then(|| enum_words(kind.as_str_name(), "BACKEND_KIND_")),
            ),
            ("implementation", backend.implementation.clone()),
            ("version", backend.version.clone()),
            ("id", backend.id.clone()),
            ("label", backend.label.clone()),
            (
                "network",
                (network != BackendNetwork::Unspecified)
                    .then(|| enum_words(network.as_str_name(), "BACKEND_NETWORK_")),
            ),
        ];
        for (name, value) in details {
            if let Some(value) = value {
                println!("  {name}: {}", escape_control(&value));
            }
        }
        let serves: Vec<String> = backend
            .serves
            .iter()
            .map(|served| {
                format!(
                    "{} {}",
                    escape_control(&served.unit),
                    escape_control(&served.method)
                )
            })
            .collect();
        println!("  serves: {}", serves.join(", "));
    }

    Ok(())
}

/// Turns a proto enum name such as `BACKEND_KIND_LIGHTNING_NODE` into `lightning node`
fn enum_words(name: &str, prefix: &str) -> String {
    name.trim_start_matches(prefix)
        .to_lowercase()
        .replace('_', " ")
}
