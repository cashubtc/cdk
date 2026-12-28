use std::str::FromStr;

use anyhow::{bail, Result};
use cdk::nuts::PaymentMethod;
use cdk_common::terminal::escape_control;
use clap::Args;
use tonic::transport::Channel;
use tonic::Request;

use crate::payment_method::payment_method_service_client::PaymentMethodServiceClient;
use crate::payment_method::{
    BackendKind, BackendNetwork, Bolt11MeltMethodOptions, Bolt11MintMethodOptions,
    Bolt12MintMethodOptions, ListPaymentBackendsRequest, UpdateDisabledRequest,
    UpdateMeltMethodRequest, UpdateMintMethodRequest, UpdateMintMethodResponse,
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
    /// The payment method for minting (e.g., "bolt11" or "bolt12")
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
    /// Whether the mint supports descriptions on bolt11 invoices or bolt12 offers
    #[arg(long)]
    description: Option<bool>,
}

impl UpdateMintMethodCommand {
    fn to_request(&self) -> UpdateMintMethodRequest {
        let (options, bolt12_options) = match self.description {
            Some(description)
                if PaymentMethod::from_str(&self.method).is_ok_and(|m| m.is_bolt12()) =>
            {
                (None, Some(Bolt12MintMethodOptions { description }))
            }
            Some(description) => (Some(Bolt11MintMethodOptions { description }), None),
            None => (None, None),
        };

        UpdateMintMethodRequest {
            method: self.method.clone(),
            unit: self.unit.clone(),
            min_amount: self.min_amount,
            max_amount: self.max_amount,
            options,
            method_name: self.method_name.clone(),
            bolt12_options,
        }
    }
}

fn format_returned_mint_method_settings(response: &UpdateMintMethodResponse) -> String {
    let min_amount = response
        .min_amount
        .map_or_else(|| "none".to_string(), |a| a.to_string());
    let max_amount = response
        .max_amount
        .map_or_else(|| "none".to_string(), |a| a.to_string());
    let method_name = response.method_name.as_deref().unwrap_or("none");
    let reported_description = response
        .bolt12_options
        .as_ref()
        .map(|o| o.description)
        .or_else(|| response.options.as_ref().map(|o| o.description))
        .map_or_else(|| "none".to_string(), |d| d.to_string());

    format!(
        "min_amount={min_amount}, max_amount={max_amount}, method_name={method_name}, description={reported_description}"
    )
}

fn validate_update_mint_method_response(
    request: &UpdateMintMethodRequest,
    response: &UpdateMintMethodResponse,
) -> Result<()> {
    if let Some(requested) = &request.bolt12_options {
        let has_other_updates = request.min_amount.is_some()
            || request.max_amount.is_some()
            || request.method_name.is_some();
        let partial_note = if has_other_updates {
            format!(
                " Other requested fields may already have been applied; server returned: {}",
                format_returned_mint_method_settings(response)
            )
        } else {
            String::new()
        };

        match &response.bolt12_options {
            Some(actual) if actual == requested => {}
            Some(actual) => {
                bail!(
                    "Server returned bolt12 description={} instead of requested {}.{}",
                    actual.description,
                    requested.description,
                    partial_note
                );
            }
            None => {
                bail!(
                    "Server did not confirm bolt12_options; it may be an older version that ignored the BOLT12 description update.{partial_note}"
                );
            }
        }
    }
    Ok(())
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
    let request = sub_command_args.to_request();
    let response = client
        .update_mint_method(Request::new(request.clone()))
        .await?
        .into_inner();

    validate_update_mint_method_response(&request, &response)?;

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
    if let Some(options) = response.bolt12_options {
        println!("  Bolt12 description: {}", options.description);
    } else if let Some(options) = response.options {
        if PaymentMethod::from_str(&response.method).is_ok_and(|m| m.is_bolt12()) {
            println!("  Bolt12 description: {}", options.description);
        } else {
            println!("  Bolt11 description: {}", options.description);
        }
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

    for (index, backend) in response.backends.into_iter().enumerate() {
        println!("backend {}", index + 1);
        let kind =
            BackendKind::try_from(backend.kind).map_or("unrecognized", |kind| kind.as_str_name());
        let network = BackendNetwork::try_from(backend.network)
            .map_or("unrecognized", |network| network.as_str_name());
        let details = [
            ("kind", describe_enum(kind, "BACKEND_KIND_")),
            ("implementation", backend.implementation),
            ("version", backend.version),
            ("id", backend.id),
            ("label", backend.label),
            ("network", describe_enum(network, "BACKEND_NETWORK_")),
        ];
        for (name, value) in details {
            if let Some(value) = value {
                println!("  {name}: {}", escape_control(&value));
            }
        }
        let serves: Vec<String> = backend
            .serves
            .iter()
            .map(|served| format!("{} {}", served.unit, served.method))
            .collect();
        println!("  serves: {}", escape_control(&serves.join(", ")));
    }

    Ok(())
}

/// Describes a proto enum name in words, or returns `None` if unspecified
fn describe_enum(name: &str, prefix: &str) -> Option<String> {
    let words = name
        .trim_start_matches(prefix)
        .to_lowercase()
        .replace('_', " ");
    (words != "unspecified").then_some(words)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        command: UpdateMintMethodCommand,
    }

    fn parse_request(args: &[&str]) -> UpdateMintMethodRequest {
        TestCli::parse_from(args).command.to_request()
    }

    #[test]
    fn description_flag_maps_to_expected_option_field() {
        let cases = [
            (
                &["test", "--method", "bolt11", "--description", "true"][..],
                Some(Bolt11MintMethodOptions { description: true }),
                None,
            ),
            (
                &["test", "--method", "bolt12", "--description", "false"][..],
                None,
                Some(Bolt12MintMethodOptions { description: false }),
            ),
            (
                &["test", "--method", "BOLT12", "--description", "true"][..],
                None,
                Some(Bolt12MintMethodOptions { description: true }),
            ),
            (&["test", "--method", "bolt11"][..], None, None),
            (&["test", "--method", "bolt12"][..], None, None),
            (
                &["test", "--method", "onchain", "--description", "true"][..],
                Some(Bolt11MintMethodOptions { description: true }),
                None,
            ),
        ];

        for (args, expected_options, expected_bolt12) in cases {
            let request = parse_request(args);
            assert_eq!(request.options, expected_options, "{args:?}");
            assert_eq!(request.bolt12_options, expected_bolt12, "{args:?}");
        }
    }

    #[test]
    fn bolt12_description_update_rejects_legacy_field_5_only_response() {
        let request = parse_request(&["test", "--method", "bolt12", "--description", "false"]);
        let legacy_response = UpdateMintMethodResponse {
            unit: "sat".to_string(),
            method: "bolt12".to_string(),
            min_amount: Some(1),
            max_amount: Some(1_000),
            options: Some(Bolt11MintMethodOptions { description: true }),
            method_name: None,
            bolt12_options: None,
        };

        let err = validate_update_mint_method_response(&request, &legacy_response)
            .expect_err("legacy server omitting bolt12_options must not appear to succeed");
        assert!(err.to_string().contains("bolt12_options"), "{err}");

        let mismatched_response = UpdateMintMethodResponse {
            bolt12_options: Some(Bolt12MintMethodOptions { description: true }),
            ..legacy_response.clone()
        };
        let err = validate_update_mint_method_response(&request, &mismatched_response)
            .expect_err("mismatched bolt12_options must fail");
        assert!(err.to_string().contains("instead of requested"), "{err}");

        let confirmed_response = UpdateMintMethodResponse {
            options: Some(Bolt11MintMethodOptions { description: false }),
            bolt12_options: Some(Bolt12MintMethodOptions { description: false }),
            ..legacy_response.clone()
        };
        validate_update_mint_method_response(&request, &confirmed_response)
            .expect("confirmed bolt12_options should succeed");

        // Omitting --description continues to accept legacy field-5-only responses.
        let no_desc_cli =
            TestCli::parse_from(["test", "--method", "bolt12", "--max-amount", "500"]);
        let no_desc_req = no_desc_cli.command.to_request();
        validate_update_mint_method_response(&no_desc_req, &legacy_response)
            .expect("omitted description should still accept legacy field-5 response");

        // Combined update against a legacy server warns about partially applied fields
        // and reports the server's returned settings.
        let combined_cli = TestCli::parse_from([
            "test",
            "--method",
            "bolt12",
            "--description",
            "false",
            "--max-amount",
            "500",
        ]);
        let combined_req = combined_cli.command.to_request();
        let partial_response = UpdateMintMethodResponse {
            max_amount: Some(500),
            ..legacy_response
        };
        let err = validate_update_mint_method_response(&combined_req, &partial_response)
            .expect_err(
                "combined update against legacy server must fail with partial-update details",
            );
        let msg = err.to_string();
        assert!(
            msg.contains("Other requested fields may already have been applied"),
            "{msg}"
        );
        assert!(msg.contains("max_amount=500"), "{msg}");
        assert!(msg.contains("description=true"), "{msg}");
    }
}
