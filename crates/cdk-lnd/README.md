# CDK LND

[![crates.io](https://img.shields.io/crates/v/cdk-lnd.svg)](https://crates.io/crates/cdk-lnd)
[![Documentation](https://docs.rs/cdk-lnd/badge.svg)](https://docs.rs/cdk-lnd)
[![MIT licensed](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/cashubtc/cdk/blob/main/LICENSE)

**ALPHA** This library is in early development, the API will change and should be used with caution.

LND (Lightning Network Daemon) backend implementation for the Cashu Development Kit (CDK).

Full BOLT11 payments allow circular payments back to the same LND node by
default, including payments between applications sharing a node. These require a
viable route and liquidity, and peers must permit the selected circular route.
Routing fees remain subject to the payment's fee limit. This does not enable
partial self-payments through the separate MPP routing path.

Backend initialization calls LND's `GetInfo` once and caches the node pubkey
and invoice network. LND must be reachable and the macaroon must permit
`info:read` (or `/lnrpc.Lightning/GetInfo` for an RPC-restricted macaroon).
`admin.macaroon` already permits this. Restricted macaroons must be updated
before upgrading; otherwise initialization returns an error.

Invoices for another network are rejected when quoting and before dispatch.
When `allow_self_payment` is false, self-payments are rejected locally before
dispatch. Existing paid or pending outgoing payments are reconciled first.

By default, BOLT11 invoices carry no route hints for private (unannounced)
channels, so a node reachable only through private channels may not receive
external payments. Set `expose_private_channels` to `true` to let LND add those
hints. They disclose the hinted channels and peers to anyone who sees the invoice.

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
cdk-lnd = "*"
```

## Configuration for cdk-mintd

### Config File

```toml
[payment_backend]
backend = "lnd"

[lnd]
address = "https://localhost:10009"
cert_file = "/path/to/.lnd/tls.cert"
macaroon_file = "/path/to/.lnd/data/chain/bitcoin/mainnet/admin.macaroon"
fee_percent = 0.02       # Optional, defaults to 2%
reserve_fee_min = 2      # Optional, defaults to 2 sats
allow_self_payment = true # Optional, defaults to true
expose_private_channels = false # Optional, defaults to false
```

### Environment Variables

All configuration can be set via environment variables:

| Variable | Description | Required |
|----------|-------------|----------|
| `CDK_MINTD_PAYMENT_BACKEND` | Set to `lnd` | Yes |
| `CDK_MINTD_LND_ADDRESS` | LND gRPC address (e.g., `https://localhost:10009`) | Yes |
| `CDK_MINTD_LND_CERT_FILE` | Path to LND TLS certificate | Yes |
| `CDK_MINTD_LND_MACAROON_FILE` | Path to LND macaroon file | Yes |
| `CDK_MINTD_LND_FEE_PERCENT` | Fee percentage (default: `0.02`) | No |
| `CDK_MINTD_LND_RESERVE_FEE_MIN` | Minimum fee in sats (default: `2`) | No |
| `CDK_MINTD_LND_ALLOW_SELF_PAYMENT` | Allow circular payments back to this LND node (default: `true`) | No |
| `CDK_MINTD_LND_EXPOSE_PRIVATE_CHANNELS` | Include private channel route hints in BOLT11 invoices (default: `false`) | No |

### Example

```bash
export CDK_MINTD_PAYMENT_BACKEND=lnd
export CDK_MINTD_LND_ADDRESS=https://127.0.0.1:10009
export CDK_MINTD_LND_CERT_FILE=/home/user/.lnd/tls.cert
export CDK_MINTD_LND_MACAROON_FILE=/home/user/.lnd/data/chain/bitcoin/mainnet/admin.macaroon
cdk-mintd
```

## Minimum Supported Rust Version (MSRV)

This crate supports Rust version **1.75.0** or higher.

## License

This project is licensed under the [MIT License](../../LICENSE).
