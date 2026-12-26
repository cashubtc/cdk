# Testing Guide

This document describes CDK's five-tier testing architecture, where new tests belong, and the canonical commands to run each tier locally and in CI.

## Five-Tier Testing Architecture

| Tier | Scope | External Services | Primary Entry Points |
| --- | --- | --- | --- |
| **Tier 1: Crate Unit Tests** | Pure Rust logic, protocol types, crypto, config parsing, state machines (`#[cfg(test)] mod tests`) | None | `just test-units`, `cargo test --lib --workspace --exclude cdk-postgres --exclude cdk-integration-tests` |
| **Tier 2: Conformance & Crate `tests/`** | Trait conformance suites (`wallet_db_test!`, `mint_db_test!`) and crate-level `crates/<pkg>/tests/` (loopback gRPC/HTTP, pool metrics) | None (except `cdk-postgres` requires PostgreSQL) | `cargo test --lib -p cdk-sqlite -p cdk-redb`, `cargo test --tests -p cdk-mint-rpc` |
| **Tier 3: In-Process Protocol Integration** | Multi-crate Cashu protocol flows running Mint + Wallet in-process (`integration_tests_pure`, `test_swap_flow`, `wallet_saga`, `mint`, `mint_connector_*`, `mint_ws_shutdown`, `nwc_e2e`, `nip17_inbox_e2e`) | Optional local `nostr-rs-relay` for Nostr E2E (skipped if absent) | `just test-pure [memory\|sqlite]`, `just test` |
| **Tier 4: External Daemon, Regtest & Interop E2E** | Full-stack tests against spawned `cdk-mintd`, `bitcoind`, CLN, LND, LDK Node, Redis, PostgreSQL, Keycloak, gRPC payment processor, external signatory, and Nutshell Docker container | Bitcoin/LN daemons, Postgres, Redis, Docker | `just itest`, `just fake-mint-itest`, `just fake-auth-mint-itest`, `just itest-payment-processor`, `just test-nutshell`, `just test-redis` |
| **Tier 5: Bindings, WASM, Fuzz, Mutation & Docs** | UniFFI bindings (Python, Dart, Kotlin, Swift, Go), `wasm32-unknown-unknown` builds/tests, 42 `cargo-fuzz` harnesses, `cargo-mutants`, doc tests, strict rustdoc | Language toolchains / Nix shells | `just ffi-test`, `just test-wasm`, `just fuzz`, `just mutants`, `just docs-strict` |

## Where Does My New Test Go?

| What you are testing | Target tier | Location |
| --- | --- | --- |
| NUT serialization/deserialization, DHKE/DLEQ/P2PK/HTLC crypto, fee math, state transitions, config parsing | Tier 1 | Inline `#[cfg(test)] mod tests` in the owning crate (`cashu`, `cdk`, `cdk-mintd`, etc.) |
| New `WalletDatabase` or `MintDatabase` backend or method invariant | Tier 2 | `crates/cdk-common/src/database/{wallet,mint}/test/` macro suite (`wallet_db_test!` / `mint_db_test!`) |
| Public crate client/server transport behavior over loopback sockets (e.g., Tonic gRPC, HTTP limits) | Tier 2 | `crates/<pkg>/tests/*.rs` (only if public APIs suffice; see rule below) |
| Wallet ↔ Mint protocol flows (mint, swap, melt, NUT-07/10/11/12/14/17/19/20, sagas, `MintConnector` parity) | Tier 3 | `crates/cdk-integration-tests/tests/integration_tests_pure.rs`, `test_swap_flow.rs`, `wallet_saga.rs`, or `mint_connector_*.rs` |
| Real Bitcoin/Lightning settlement (BOLT11, BOLT12, on-chain BDK, CLN/LND/LDK Node), external signatory/payment processor, OIDC auth, Nutshell interop | Tier 4 | `crates/cdk-integration-tests/tests/{regtest,happy_path_mint_wallet,bolt12,onchain_regtest,fake_wallet,fake_auth,async_melt,wallet_repository,test_fees}.rs` driven by `misc/*.sh` |
| FFI surface changes on `Wallet` / `WalletRepository` | Tier 5 | `crates/cdk-ffi/tests/` and `bindings/<lang>/` |
| Parsing untrusted inputs or cryptographic invariants | Tier 5 | `fuzz/fuzz_targets/` (`fuzz/Cargo.toml`) |

## Test Hygiene Rules

1. **Tier 1 must stay fast and isolated**: No `std::thread::sleep` / `tokio::time::sleep` polling loops, no real network sockets, and no external daemons.
2. **Never leak temporary files or write to CWD**: Always isolate filesystem state in a unique temporary directory cleaned up automatically on drop (`tempfile::TempDir` when already in `dev-dependencies`, or a small RAII drop guard). Never hardcode `/tmp/<fixed-name>` or relative CWD filenames without unique names and drop cleanup (including SQLite `-wal`/`-shm` sidecars).
3. **Crate-level `tests/` vs inline `#[cfg(test)]`**: Place loopback socket/gRPC tests in `crates/<pkg>/tests/` whenever they can exercise the crate's public API (for example, `crates/cdk-mint-rpc/tests/grpc_server.rs`), and wire `--tests -p <pkg>` into `justfile` and `flake.nix`. Keep tests inline under `#[cfg(test)]` when they genuinely depend on `pub(crate)` test hooks or internal seams (for example, `crates/cdk-signatory/src/proto/client.rs` uses `pub(crate)` work-pool saturation helpers) rather than widening public visibility solely for tests.
4. **Prefer Tier 3 in-process harnesses over Tier 4 daemons**: If a test only needs Cashu protocol behavior with fake payments, write it in Tier 3 (`integration_tests_pure` / `DirectMintConnection` / in-process `Mint`) instead of spawning `cdk-mintd` or regtest nodes.
5. **Reuse shared shell helpers in Tier 4**: Scripts under `misc/` must source `misc/itest_helpers.sh` and use `wait_for_http_ready`, `run_bin` / `run_bin_bg`, and `run_test` rather than duplicating `curl` polling loops or fixed `sleep` delays. Clean up temporary directories on exit (after optional diagnostics collection).

## Canonical Commands

### Tier 1 & Tier 2: Unit, Conformance & Crate Tests

```bash
# Workspace unit tests, crate integration tests (cdk-mint-rpc, cdk-sqlite), and doc tests
just test-units

# Workspace unit tests + in-process `mint` integration test
just test

# Format, Nix format, typos, clippy, and unit tests
just quick-check

# Full pre-commit check (lint + clippy + test)
just final-check

# Single crate or single test
cargo test -p cashu --lib
cargo test -p cdk-sqlite --lib --tests
cargo test -p cdk-sqlite --lib --features sqlcipher
cargo test -p cdk-redb --lib
cargo test -p cdk-mint-rpc --lib --tests
cargo test -p cdk-nostr --lib --all-features
```

PostgreSQL conformance and pool metrics tests (inside `nix develop`):

```bash
start-postgres
cargo test -p cdk-postgres --features prometheus -- --test-threads 8
cargo test -p cdk-integration-tests --test signatory_rotation
stop-postgres
```

### Tier 3: In-Process Protocol Integration Tests

```bash
# Pure integration suites with in-memory DB (also runs nip17_inbox_e2e,
# mint_connector_direct, mint_connector_http, and mint_ws_shutdown)
just test-pure memory

# Pure integration suites with SQLite DB
just test-pure sqlite

# Individual test binary
CDK_TEST_DB_TYPE=memory cargo test -p cdk-integration-tests --test integration_tests_pure -- --test-threads 1
CDK_TEST_DB_TYPE=sqlite cargo test -p cdk-integration-tests --test test_swap_flow -- --test-threads 1
CDK_TEST_DB_TYPE=memory cargo test -p cdk-integration-tests --test wallet_saga -- --test-threads 1
```

### Tier 4: External Daemon, Regtest & Interop Tests

Enter the appropriate Nix shell first (`nix develop .#regtest` for regtest/fake-mint/payment-processor; `nix develop .#integration` or `nix develop .#nutshell` for Docker-backed tests):

```bash
# Regtest integration tests (CLN, LND, and LDK Node mints)
just itest SQLITE              # all suites (ln + onchain)
just itest-ln SQLITE           # lightning suites only
just itest-onchain SQLITE      # dedicated on-chain BDK suite
just itest POSTGRES            # with local PostgreSQL

# Fake-wallet mint daemon tests (embedded + external gRPC signatory)
just fake-mint-itest SQLITE
just fake-mint-itest POSTGRES

# gRPC payment processor integration tests (FAKEWALLET | CLN | LND)
just itest-payment-processor CLN

# OIDC blind-auth integration tests (requires running OIDC provider, e.g., Keycloak)
just fake-auth-mint-itest SQLITE http://127.0.0.1:8080/realms/cdk-test-realm/.well-known/openid-configuration

# Nutshell interoperability tests (requires Docker)
just test-nutshell

# Redis cache tests (single-node + 3-node cluster, inside `nix develop`)
just test-redis

# Interactive regtest environment (see REGTEST_GUIDE.md)
just regtest
just mint-test
```

### Tier 5: WASM, FFI, Bindings, Docs, Fuzz & Mutation Testing

```bash
# WASM compile checks and Node/wasm-bindgen unit tests (inside `nix develop`)
just check-wasm
just test-wasm

# Doc tests and strict rustdoc checks
cargo test --doc
just docs-strict

# FFI & language binding tests (see nix shells `.#ffi` and `.#bindings`)
just ffi-test
just binding-python && just test-python
just binding-dart && just test-dart
just binding-kotlin && just test-kotlin
just binding-go && just test-go
just binding-swift && just test-swift

# Fuzzing (42 harnesses in fuzz/Cargo.toml, requires nightly)
just fuzz-list
just fuzz fuzz_token 60 4

# Mutation testing
just mutants cashu
just mutants-quick
```

## Nix DevShells & CI Checks

| Nix DevShell | Included Tooling | Typical Use |
| --- | --- | --- |
| `nix develop` (`.#stable`) | Stable Rust, PostgreSQL, Redis, `buf`, `wasm-bindgen-cli`, Node, `cargo-nextest`, `cargo-mutants` | Tiers 1–3, Redis, Postgres, WASM, docs |
| `nix develop .#regtest` | Stable + `bitcoind`, CLN, LND, `mprocs`, `nostr-rs-relay`, pre-built itest harness binaries | Tier 4 regtest & Nostr relay tests |
| `nix develop .#integration` | Regtest + Docker client + Python | Tier 4 auth/Docker & full integration runs |
| `nix develop .#nutshell` | Minimal Stable + Docker client | Nutshell interop tests |
| `nix develop .#ffi` / `.#bindings` | Stable + Python / Dart / JDK 17 / Go | Tier 5 FFI & language bindings |
| `nix develop .#coverage` | Integration + `cargo-llvm-cov` | Coverage (`just coverage`) |
| `nix develop .#msrv` | Rust 1.85.0 | MSRV compile checks |
| `nix develop .#nightly` | Nightly Rust | Fuzzing, nightly rustfmt |

Any flake check can also be run directly in a sandboxed Nix build, for example:

```bash
nix build -L .#checks.x86_64-linux.pr-unit-tests
nix build -L .#checks.x86_64-linux.strict-docs
nix build -L .#checks.x86_64-linux.wasm-cdk-common-tests
nix build -L .#checks.x86_64-linux.postgres-tests
```

## Key Environment Variables

| Variable | Purpose |
| --- | --- |
| `CDK_TEST_DB_TYPE` | Storage backend for Tier 3 pure tests (`memory` or `sqlite`) |
| `CDK_TEST_MINT_URL` / `_2` / `_3` | Primary (CLN `:8085`), secondary (LND `:8087`), and tertiary (LDK Node `:8089`) regtest mint URLs |
| `CDK_TEST_REGTEST` | Set to `1` when running against live regtest nodes |
| `CDK_TEST_LIGHTNING_CLIENT` | Lightning client node used to pay/receive invoices in regtest (`lnd` or `cln`) |
| `CDK_MINTD_DATABASE` | Mint DB engine for Tier 4 shell runners (`SQLITE` or `POSTGRES`) |
| `CDK_MINTD_DATABASE_URL` | PostgreSQL connection URL (exported by `nix develop`) |
| `CDK_MINTD_CACHE_REDIS_URL` / `CDK_MINTD_CACHE_REDIS_CLUSTER_NODES` | Single-node and cluster Redis endpoints for `just test-redis` |
| `CDK_ITEST_ARCHIVE` | Path to a pre-built `cargo nextest archive` tarball (e.g., `.#itest-archive`) used by `misc/itest_helpers.sh` |
| `CDK_NEXTEST_EXTRACT_ROOT` | Cache root for one-time nextest archive extraction (default: `${TMPDIR:-/tmp}/cdk-nextest-extract`) |
| `CDK_LN_DIAGNOSTICS_DIR` | Output directory where `misc/itests.sh` saves CLN diagnostics on failure before cleanup |

For interactive regtest workflows, see [REGTEST_GUIDE.md](REGTEST_GUIDE.md).
