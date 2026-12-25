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
Incoming invoice reconciliation before the first settled invoice also calls
`ListInvoices`, which requires `invoices:read` (or
`/lnrpc.Lightning/ListInvoices` for an RPC-restricted macaroon).
`admin.macaroon` already permits both. Restricted macaroons must be updated
before upgrading; otherwise initialization, invoice creation, or incoming
invoice streaming returns an error.

The backend persists incoming settlement cursors, pending replay records, and
outgoing stale-failure barriers in the configured `kv_store`. Callers that
require durability across restarts must supply a persistent `kv_store` rather
than an in-memory database.

Invoices for another network are rejected when quoting and before dispatch.
When `allow_self_payment` is false, self-payments are rejected locally before
dispatch. Existing paid or pending outgoing payments are reconciled first.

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

### Example

```bash
export CDK_MINTD_PAYMENT_BACKEND=lnd
export CDK_MINTD_LND_ADDRESS=https://127.0.0.1:10009
export CDK_MINTD_LND_CERT_FILE=/home/user/.lnd/tls.cert
export CDK_MINTD_LND_MACAROON_FILE=/home/user/.lnd/data/chain/bitcoin/mainnet/admin.macaroon
cdk-mintd
```

## Pending outgoing payments

Regular BOLT11 payments wait briefly (up to 10 seconds) on `SendPaymentV2` so
fast payments settle in a single RPC, and return `Pending` when LND keeps a
payment `INITIATED` or `IN_FLIGHT` (such as hold invoices or slow HTLCs).
Status checks return the current payment state without waiting for settlement.
Dispatch acknowledgement and status lookups have a 10-second timeout; a timeout
is an indeterminate result, never a terminal payment failure.

The backend tracks in-flight and ambiguously dispatched outgoing payments in
memory. While `wait_payment_event()` is consumed (as it is by the mint), a
background monitor tracks each pending payment by hash and emits
`PaymentSuccessful` or `PaymentFailed` events for the mint's saga handlers.
Ambiguously dispatched payments that LND never reports stop being polled after
bounded consecutive missing/stale checks without failing the melt, leaving
reconciliation to status checks. Tracking resumes after stream interruptions
within the same backend instance (terminal events dropped before the
subscriber's next poll are replayed on reconnect; consumers that log handler
errors or relay events asynchronously and keep polling rely on status checks
for recovery). After a process restart, callers must reconcile outstanding
payments through status checks. Cancelling or dropping the event subscription
stops its monitors without cancelling Lightning payments.

## Minimum Supported Rust Version (MSRV)

This crate supports Rust version **1.75.0** or higher.

## License

This project is licensed under the [MIT License](../../LICENSE).
