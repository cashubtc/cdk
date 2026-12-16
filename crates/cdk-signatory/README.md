# CDK Signatory

[![crates.io](https://img.shields.io/crates/v/cdk-signatory.svg)](https://crates.io/crates/cdk-signatory)
[![Documentation](https://docs.rs/cdk-signatory/badge.svg)](https://docs.rs/cdk-signatory)
[![MIT licensed](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/cashubtc/cdk/blob/main/LICENSE)

**ALPHA** This library is in early development, the API will change and should be used with caution.

Signing utilities and a standalone gRPC signatory service for the Cashu Development Kit (CDK).
The standalone service lets `cdk-mintd` use a remote signing process instead of keeping mint
signing keys in the mint daemon process.

## Components

This crate includes:
- A `Signatory` trait for blind signing, proof verification, and keyset rotation
- A database-backed signatory implementation
- A gRPC client and server for remote signing
- The `signatory` binary for running the standalone service

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
cdk-signatory = "*"
```

Or build the standalone binary from this workspace:

```bash
cargo build --release -p cdk-signatory --bin signatory
```

## Quick Start

The standalone binary uses SQLite by default. It stores its database and seed file in the work
directory. If `CDK_MINTD_MNEMONIC` is set, that mnemonic is used as the seed. Otherwise, the
binary reads `<work-dir>/seed` or creates a new mnemonic there on first start.

The gRPC server expects TLS files in the certs directory. The helper script creates the files
needed by both the signatory server and `cdk-mintd`.

```bash
mkdir -p ~/.cdk-signatory
bash crates/cdk-signatory/generate_certs.sh ~/.cdk-signatory

cargo run -p cdk-signatory --bin signatory -- \
  --work-dir ~/.cdk-signatory \
  --certs ~/.cdk-signatory \
  --listen-addr 127.0.0.1 \
  --listen-port 15060 \
  --enable-logging \
  --log-level info
```

For a built release binary:

```bash
./target/release/signatory \
  --work-dir ~/.cdk-signatory \
  --certs ~/.cdk-signatory
```

## Options

Show all CLI options:

```bash
cargo run -p cdk-signatory --bin signatory -- --help
```

Common options:

| Option | Description | Default |
|--------|-------------|---------|
| `--work-dir` | Directory for the SQLite database and seed file | `~/.cdk-signatory` |
| `--certs` | Directory containing `server.pem`, `server.key`, and `ca.pem` | Same as `--work-dir` |
| `--listen-addr` | gRPC bind address | `127.0.0.1` |
| `--listen-port` | gRPC bind port | `15060` |
| `--units` | Supported unit in `name,input_fee_ppk,max_order` format | `sat,0,32` |
| `--enable-logging` | Enable tracing output | `false` |
| `--log-level` | Log level when logging is enabled | `debug` |
| `--keyset-refresh-interval-ms` | How often to reload keysets from the shared database; `0` disables it | `0` |
| `--rotation-interval-secs` | Age at which an active keyset rotates automatically; `0` disables it | `0` |
| `--keyset-final-expiry-secs` | Rolling NUT-02 `final_expiry` TTL (`now + ttl`) for auto-rotated keysets; `0` inherits the active keyset's `final_expiry` | `0` |

`--units` can be repeated to support multiple units. `max_order` controls the generated powers-of-two
amounts, from `2^0` through `2^(max_order - 1)`.

`--keyset-refresh-interval-ms` is only needed when several signatory processes
share one database: each then picks up another's keyset rotation within one
interval rather than at the next restart. A mint running an embedded signatory
configures the same reload with `[info].keyset_refresh_interval_ms`.

`--rotation-interval-secs` and `--keyset-final-expiry-secs` configure automatic
keyset rotation on the signatory host. When `--keyset-final-expiry-secs` is
non-zero, each automatically rotated keyset sets `final_expiry = now + ttl`
instead of copying the previous keyset's `final_expiry` verbatim (existing
keysets are not modified retroactively). When both flags are non-zero,
`--keyset-final-expiry-secs` must be strictly greater than
`--rotation-interval-secs` (for example, `7776000` for 90-day rotation and
`31536000` for a 365-day lifetime, leaving ~275 days after retirement for
redemption). `--keyset-final-expiry-secs` has no effect when
`--rotation-interval-secs` is `0`.

## Configuration for cdk-mintd

### Config File

Point `cdk-mintd` at the remote signatory with `[signatory].enabled = true`:

```toml
[signatory]
enabled = true
address = "127.0.0.1"
port = 15060
tls_dir = "/home/user/.cdk-signatory"
allow_insecure = false
```

`tls_dir` must contain `ca.pem`, `client.pem`, and `client.key` for the `cdk-mintd` gRPC client.
The same directory created by `generate_certs.sh` can be used for both services.

### Environment Variables

All `cdk-mintd` signatory configuration can also be set via environment variables:

| Variable | Description | Required |
|----------|-------------|----------|
| `CDK_MINTD_SIGNATORY_ENABLED` | Enable the remote signatory client | Yes |
| `CDK_MINTD_SIGNATORY_ADDRESS` | Remote signatory address | No |
| `CDK_MINTD_SIGNATORY_PORT` | Remote signatory port | No |
| `CDK_MINTD_SIGNATORY_TLS_DIR` | Directory with client TLS files | Recommended |
| `CDK_MINTD_SIGNATORY_ALLOW_INSECURE` | Allow connecting without TLS | No |

Example:

```bash
export CDK_MINTD_SIGNATORY_ENABLED=true
export CDK_MINTD_SIGNATORY_ADDRESS=127.0.0.1
export CDK_MINTD_SIGNATORY_PORT=15060
export CDK_MINTD_SIGNATORY_TLS_DIR="$HOME/.cdk-signatory"
cdk-mintd
```

## Security Notes

- Back up the seed file or set a stable `CDK_MINTD_MNEMONIC`; losing the seed loses access to the
  mint signing keys.
- Keep `server.key`, `client.key`, and the seed file private.
- Use TLS for remote deployments. `allow_insecure = true` should only be used for local testing.

## License

This project is licensed under the [MIT License](../../LICENSE).
