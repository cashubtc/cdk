# CDK Federation Cleanup & Refactoring Implementation Plan

- **Branch:** `refactor/federation-cleanup`
- **Baseline Commit:** `91dd05ffb` (`bls-federation`)
- **Baseline Footprint:** ~307,000 LOC across ~330 Rust files (~160k prod / ~147k test), 667 `pub struct`, 164 `pub enum`, 3,172 `pub fn`, 433 `validate*` functions, 42 `#[allow(clippy::too_many_arguments)]`
- **Target Outcome:** Clear crate/module boundaries, consolidated duplicate code, drastic line-count reduction (~30k–45k net LOC removed + ~64k LOC moved to proper crates), elimination of major code smells, and fixes for confirmed real product bugs.

> [!IMPORTANT]
> **Standing rules ([`docs/federation/design-decisions.md`](federation/design-decisions.md)):**
> - **Cut-through:** Federation is undeployed. Federation-only formats, schemas, wire types, and APIs may change cleanly in place with regenerated golden vectors and no compatibility shims.
> - **Standalone CDK compatibility:** Standalone CDK behavior, public APIs, defaults, serialization, and dependency trees must NOT change (verified via `python3 scripts/check_standalone_api.py`).
> - **Code standards (`AGENTS.md`):** No `unsafe`, no production `.unwrap()`, `thiserror` over `anyhow`, fully qualified `tracing::*`, `mod x;` separate files (no inline `mod` except `tests`/`benches`), `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `RUST_MIN_STACK=16777216` for federation tests.
> - **Bug ledger discipline:** Only record **confirmed real product bugs** (bugs in shipped production behavior, correctness, security, performance, or operational observability — not lint cleanups or test-only refactors).

---

## Workflow & Compaction Gates

Execute sequentially from **Milestone 1 → Milestone 5**:

1. Implement each sub-milestone cleanly, confirming any suspected product bug before fixing it and adding regression tests for every confirmed bug.
2. Run affected crate tests (`RUST_MIN_STACK=16777216`), `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings` on affected crates, and `python3 scripts/check_standalone_api.py` when crate deps or public APIs change.
3. Update this document's **Master Status Tracker**, **Confirmed Product Bugs Fixed**, and **Milestone Progress & LOC Ledger** with verified results.
4. Commit the milestone cleanly.
5. Present a short report of milestone achievements and **pause to ask the user to `/compact`** before starting the next milestone.

### Verification Command Reference

```bash
export RUST_MIN_STACK=16777216

# Standalone API & dependency boundary check
python3 scripts/check_standalone_api.py

# Core federation test suites
cargo test -p cashu
cargo test -p cdk-common --features federation,test
cargo test -p cdk --features "mint wallet federation federation-bark" -- mint::federation
cargo test -p cdk --features "mint wallet federation federation-bark" -- wallet::federation
cargo test -p cdk-federation --all-features
cargo test -p cdk-axum --features "federation federation-bdk federation-bark iroh" -- federation::tests
cargo test -p cdk-federation-bark --all-features
cargo test -p cdk-bark --features federation-bark
cargo test -p cdk-frost --all-features
cargo test -p cdk-bitcoin-wallet --all-features
cargo test -p cdk-bdk --all-features
cargo test -p cdk-iroh --all-features
cargo test -p cdk-sqlite --features federation-bark
cargo test -p cdk-mintd --features "federation federation-bdk federation-bark iroh federation-test-utils"
cargo test -p cdk-fed-tui

# Formatting, clippy & WASM
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo check -p cdk --target wasm32-unknown-unknown
```

---

## Master Status Tracker

| Milestone | Sub-Milestone | Summary | Status | Commit |
|---|---|---|---|---|
| **M1** | **M1.1** | Confirm & fix real product bugs and dependency/test hazards | `[x]` | `3295dde2e` |
| **M1** | **M1.2** | Consolidate shared low-level primitives, macros, hex serde & FIFO cache | `[x]` | `3295dde2e` |
| **M1** | **M1.3** | Delete dead-in-production code & speculative micro-files | `[x]` | `3295dde2e` |
| **M2** | **M2.1** | Unify mint batch/single apply & extract Bark logic from `application.rs` / `projection.rs` | `[x]` | `2eaf55585` |
| **M2** | **M2.2** | Unify `KVStoreDatabase` / `KVStoreTransaction` reads via `KvRead` trait | `[x]` | `2eaf55585` |
| **M2** | **M2.3** | Factor `cdk-sql-common` helpers & split `journal.rs` (4,046 LOC) | `[x]` | `2eaf55585` |
| **M2** | **M2.4** | Deduplicate & split `cdk::wallet::federation` & clean up `cdk-fed-tui` | `[x]` | `2eaf55585` |
| **M2** | **M2.5** | Split & deduplicate `cdk-common::federation::transport.rs`, `error.rs`, `redaction.rs` | `[x]` | `2eaf55585` |
| **M3** | **M3.1** | Deduplicate `cdk-federation` engines (`operation_pipeline`, `peer_client`, `frost_signing`, `dkg_persistence`, `checkpoint_manager`, `payment_observation`, `setup`) | `[x]` | `6ca2356ef` |
| **M3** | **M3.2** | Reorganize `cdk-federation/src/` into domain modules & collapse pass-through layers | `[x]` | `6ca2356ef` |
| **M3** | **M3.3** | Thin `cdk-axum/src/federation` routes, unify error mapping & remove wildcard re-exports | `[x]` | `6ca2356ef` |
| **M3** | **M3.4** | Consolidate `cdk-mintd` flat federation files, CLI/config sprawl & operator client | `[x]` | `6ca2356ef` |
| **M3** | **M3.5** | Clean up `cdk-iroh` internals (context struct, self-dial, error reasons, dedup) | `[x]` | `6ca2356ef` |
| **M4** | **M4.1** | Deduplicate `cdk-frost` (`key_manager`, `session_redb`, `nonce`/`protocol`, crypto helpers) | `[x]` | `b5f57dedd` |
| **M4** | **M4.2** | Consolidate FROST & Bitcoin wallet/BDK boundaries, errors & broadcast/PSBT pipelines | `[x]` | `b5f57dedd` |
| **M4** | **M4.3** | Deduplicate & split `cdk-federation-bark` (`operation.rs`, `validation.rs`, `config.rs`) | `[x]` | `b5f57dedd` |
| **M4** | **M4.4** | Collapse `cdk-bark`'s 3 parallel layers into 2, deduplicate custody/runtime/signing & split god functions | `[x]` | `b5f57dedd` |
| **M5** | **M5.1** | Separate wallet-shared federation types in `cdk-common` & decouple Bark from core SQL | `[x]` | *(M5 commit)* |
| **M5** | **M5.2** | Cut-through domain simplifications (ProjectionStore, typed Bark plan, typed state-transfer, canonical JSON) | `[x]` | *(M5 commit)* |
| **M5** | **M5.3** | Relocate ~37.4k LOC of misplaced non-HTTP tests out of `cdk-axum` | `[x]` | *(M5 commit)* |
| **M5** | **M5.4** | Consolidate federation test harnesses, mocks & split `melt.rs` / mega-tests | `[x]` | *(M5 commit)* |
| **M5** | **M5.5** | Final workspace verification, clippy/fmt/standalone API check & sign-off | `[x]` | *(M5 commit)* |

---

## Confirmed Real Product Bugs Fixed

*(Populated only with real production bugs confirmed via code inspection/reproduction and verified with tests.)*

| Bug ID | Milestone | Location | Root Cause & Impact | Fix & Regression Test | Commit |
|---|---|---|---|---|---|
| **BUG-01** | M1 | `crates/cdk-bark/src/recovery_driver.rs:122-282, 429, 718` | `reconcile_from` called `source.replay_projection()` (a full-table SQL load of all 6 Bark projection tables) on every applied Bark journal entry plus twice more in `reconcile_maintenance` and frontier computation — causing $O(N \cdot \text{DB size})$ SQL queries and potential mid-loop snapshot skew during startup/catch-up replay. | Load `projection` once at the start of `reconcile_from` and pass `&projection` through entry replay, `reconcile_maintenance`, and `compute_frontier_after_reconcile_from_projection`. Verified with `cdk-bark` test suite (61 passed). | `3295dde2e` |
| **BUG-02** | M1 | `crates/cdk-iroh/src/server.rs:183, 238, 688`, `crates/cdk-iroh/src/client.rs:206` | `active_connections` was incremented manually in `accept_loop` before `serve_connection` created `ConnectionActivity` (allowing permanent gauge leak if the future was cancelled/dropped before first poll), and `Error::ShutdownTimeout` in `client.rs` omitted incrementing `metrics.timeouts`. | Moved `active_connections.fetch_add(1)` into `ConnectionActivity::new` constructed at accept time; incremented `metrics_inner().timeouts` on `ShutdownTimeout`. Added `server::tests::connection_and_stream_activity_guards_are_balanced`. | `3295dde2e` |
| **BUG-03** | M1 | `crates/cdk-bitcoin-wallet/src/chain/mod.rs:275`, `crates/cdk-bdk/Cargo.toml:15-24` | `cdk-bitcoin-wallet` failed to compile under `--no-default-features` (`E0282` in `opaque_source_id`), and `cdk-bdk` pinned unused `bdk_bitcoind_rpc = "0.22.0"` alongside `cdk-bitcoin-wallet`'s `"0.21.0"` plus unused `bdk_esplora`/`bdk_electrum` deps. | Annotated `identity: String` / feature-gating attributes in `chain/mod.rs` so `--no-default-features` compiles warning-free; removed unused BDK deps from `cdk-bdk` (moving `bdk_bitcoind_rpc = "0.21.0"` to dev-deps) and removed unused `dep:cdk-bdk` from `cdk-federation` & `cdk-frost-bip32`. | `3295dde2e` |
| **BUG-04** | M2 | `crates/cdk-fed-tui/src/wallet.rs:146-182` | `register_join` persisted a new federation via `registry.import_with_transport(...)` *before* checking whether the single-federation wallet data directory already held a different federation, then attempted a non-atomic `registry.remove(...)` rollback. A crash/error between write and remove left 2 federations in SQLite (permanently breaking `WalletRuntime::load`), overlapping member aliases failed with `AliasConflict` instead of refusing cleanly, and first joins performed two DB writes instead of one. | Inspect the source read-only via `FederationRegistry::inspect_with_transport` before mutating the registry, reject any conflicting federation immediately without touching SQLite, and persist the entry once with `dashboard_policy` on first join. Expanded `wallet::tests::join_rejects_a_different_federation_over_an_existing_wallet` to cover overlapping-alias foreign federations. | `2eaf55585` |

---

## Milestone Progress & LOC Ledger

| Milestone | Status | Net Lines Changed (`git diff --shortstat`) | Confirmed Bugs Fixed | Verification Summary | Commit |
|---|---|---|---|---|---|
| **Plan** | `[x]` | `+267` (`docs/federation-cleanup-plan.md`) | 0 | Baseline plan committed | `8d9c649f8` |
| **M1** | `[x]` | `-1,852` net LOC across 70 files (6 dead files deleted, 9 shared-primitive modules added) | 3 (`BUG-01`..`BUG-03`) | `cargo fmt --check`, clippy `-D warnings` (11 crates), `check_standalone_api.py`, 1,354 tests passed (0 failed) | `3295dde2e` |
| **M2** | `[x]` | `-1,438` net LOC across 71 files (`+18,947 / -20,385`, splitting 4 god files into 21 focused submodules) | 1 (`BUG-04`) | `cargo fmt --check`, clippy `-D warnings` (10 crates), `check_standalone_api.py`, 1,306 tests passed (0 failed) | `2eaf55585` |
| **M3** | `[x]` | `-415` net LOC across 4 crates (`cdk-axum/src/federation/*.rs` `-2,428` / −56%, `cdk-mintd/{lib,cli,config}.rs` `-3,564`, `cdk-federation/src` reorganized into 8 domain dirs) | 0 | `cargo fmt --check`, clippy `-D warnings` (`cdk-iroh`, `cdk-federation`, `cdk-axum`, `cdk-mintd`), `check_standalone_api.py`, `typos`, 1,051 tests passed (0 failed) | `6ca2356ef` |
| **M4** | `[x]` | `-360` net LOC across 118 files (`+19,793 / -20,153`; folded `cdk-frost-bip32` & `cdk-frost-bark` into `cdk-frost` for `-627` net LOC, split 5 god files into 22 focused submodules) | 0 | `cargo fmt --check`, clippy `-D warnings` (10 crates), `check_standalone_api.py`, `typos`, 1,543 tests passed (0 failed) | `b5f57dedd` |
| **M5** | `[x]` | `+327` net total LOC (`cdk-axum/src/federation/tests/` `-37,425` / −89.7% relocated into `cdk-federation/tests/node/` & `cdk-integration-tests/tests/federation/` with exact 373-test parity; `canonical.rs` `-628`; `bark_projection.rs` `-635`; `cdk` test mocks & `melt/` `-495`) | 0 | `cargo fmt --check`, clippy `-D warnings` (19 crate configs), `check_standalone_api.py`, `typos crates/`, 2,145 tests passed (0 failed; `wasm32-unknown-unknown` stdlib unavailable in shell) | *(M5 commit)* |
| **Total (M1–M5)** | `[x]` | **-14,732 net prod LOC** (`-3,464` net total LOC vs `91dd05ffb` across 366+ files; federation `too_many_arguments` 42 → 35; 2 redundant crates deleted; 37.4k LOC of tests moved out of `cdk-axum`) | **4** (`BUG-01`..`BUG-04`) | All 5 milestones verified green with `check_standalone_api.py`, clippy `-D warnings`, `cargo fmt --check`, and full federation test suites | `3295dde2e`..*(M5)* |

---

## Milestone 1 — Confirmed Product Bugs, Shared Primitives & Dead Code Sweep

**Goal:** Eliminate confirmed real production bugs, remove dead-in-production code and speculative abstractions, and introduce shared low-level primitives that Milestones 2–5 build upon.

### M1.1 — Confirm & Fix Real Product Bugs and Dependency/Test Hazards
- [x] **BUG-01 (`cdk-bark/src/recovery_driver.rs`):** Confirmed & fixed $O(N \cdot \text{DB})$ full-table SQL reload inside `reconcile_from` by loading `projection` once per reconcile pass.
- [x] **Audit note (`cdk-federation/src/dkg_persistence.rs:33`):** Audited and confirmed **not a product bug** — `FederationRestSequenceTracker::window_mut` intentionally maps all 8 DKG kinds to the single `durable_dkg` window. Passing the actual `kind` is deferred to M3.1 cleanup.
- [x] **Defensive fix (`cdk-bark/src/node/incoming.rs:132-136`):** Replaced manual `max_locator_index().unwrap_or(0).checked_add(1)` with `projection.next_locator_index()` for consistency with all other allocation sites.
- [x] **BUG-02 (`cdk-iroh/src/server.rs`, `client.rs`):** Confirmed & fixed asymmetric RAII `active_connections` gauge increment + missing `timeouts` metric increment on `ShutdownTimeout`, with unit test.
- [x] **Audit note (`canonical.rs:643`, `journal.rs`):** Audited length-prefix `as u32` casts (all inputs are bounded well below 4 GiB) and internal sequential `as i64` SQL indices; uniform `sql_i64` cleanup deferred to M2.3.
- [x] **BUG-03 & workspace dependency/test hygiene:**
  - Fixed `cdk-bitcoin-wallet` `--no-default-features` compilation (`chain/mod.rs:275`).
  - Removed unused `bdk_bitcoind_rpc = "0.22.0"`, `bdk_esplora`, and `bdk_electrum` from `crates/cdk-bdk/Cargo.toml` (moved `bdk_bitcoind_rpc = "0.21.0"` to dev-deps for regtest).
  - Removed unused `dep:cdk-bdk` from `crates/cdk-federation/Cargo.toml` and `crates/cdk-frost-bip32/Cargo.toml`.
  - Fixed incorrectly gated `#[cfg(all(test, feature = "federation-bdk"))]` in `crates/cdk-federation/src/state.rs:1281` so all 8 core state tests run under default features.
  - Deleted accidental duplicate tests in `crates/cdk-bitcoin-wallet/src/chain/bitcoin_rpc.rs:1350-1562` (-156 LOC).
  - Fixed `tmp.keep()` `/tmp` directory leaks in `crates/cdk-bdk/src/send/service.rs:1150` and `crates/cdk-bdk/src/recovery.rs:675`.

### M1.2 — Consolidate Shared Low-Level Primitives, Macros & Caches
- [x] Made `impl_fixed_bytes!` `const fn`, added `impl_hex_display_serde!`, migrated `FederationRecoveryBarrierId`, `setup_hash_type!`, `canonical_hash_id!`, `FederationSetupSignature`, `FederationSetupCorrelationNonce`, `FederationFrostApplicationId`, and parameterized `bark_hash_type!` by `$len` to absorb hand-copied `FederationBarkVtxoId([u8; 36])`.
- [x] Created `cdk-common::federation::hex_serde::{fixed_array,point_map,bytes,compact_bytes}` and `cdk-federation-bark::tx_serde::{single,vec}`, eliminating all 7 inline `mod` blocks across `frost_config.rs` and `cdk-federation-bark` (resolving `AGENTS.md` inline-`mod` violations).
- [x] Unified `append_hash_bytes`, `append_hash_str`, and `append_hash_bytes_u64` across `cdk-common`, `cdk-federation-bark`, and `cdk-bark`; added `From<&FederatedKeyset> for KeySet`/`KeySetInfo` and `FederatedKeyset::immutable_terms_match` in `cdk-common` (removing duplicates in `cdk/src/mint` and `cdk/src/wallet`).
- [x] Added generic `BoundedFifoMap<K, V>` in `cdk-common::federation`, migrated `FederationVerifiedOperationCache`, `FederationSignatureShareCache`, and `RetainedMeltChangeOutputs`, and moved `FederationSignatureShareCache` off the process-global raw-pointer `OnceLock` onto `FederationRuntimeConfig`.

### M1.3 — Delete Dead-in-Production Code & Speculative Abstractions
- [x] Deleted the 4 dead 3-line re-export stub files in `crates/cdk-bdk/src/{chain,error,federation,wallet_engine}.rs` (replaced with `pub use cdk_bitcoin_wallet::{chain, error, federation, wallet_engine};` in `cdk-bdk/src/lib.rs`).
- [x] Collapsed single-variant `ReceiveIntent<S>` / `ReceiveIntentAny` typestate in `cdk-bdk` (deleted `receive/receive_intent/state.rs`), deleted unused `ReplaceState<SendIntentState>`, and inlined `SendBatch<Built>::compensate` (deleted `send/batch_transaction/compensation.rs`).
- [x] Deleted the ~495-LOC dead-in-production legacy AlephBFT single-message pump (`crates/cdk-federation/src/aleph_bft_network.rs`) plus ~670 LOC of legacy-pump-only tests and dead mock helpers (`crates/cdk-axum/src/federation/tests/{operations,fixture_transport,mod}.rs`).

> **Compaction Gate 1:** After Milestone 1 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 2 — Core Domain, SQL Persistence & Mint/Wallet Deduplication

**Goal:** Eliminate the largest intra-crate duplication hotspots in `cdk::mint::federation`, `cdk::wallet::federation`, `cdk-sql-common`, `cdk-common::federation`, and `cdk-fed-tui`.

### M2.1 — Unify Mint Federation Batch & Single-Op Apply + Extract Bark Logic
- [x] Unified `apply_prepared_batch_entry_in_tx` with single-op apply for all 6 batchable operations (`MintQuote`, `MintQuotePayment`, `Mint`, `MeltQuote`, `MeltQuotePayment`, `Swap`) via `apply_prepared_single_entry`, pre-loading `completed_swap` before `begin_transaction()` and deleting `BatchEntryError` / `NeedsSingleOpFallback` (~770 LOC removed).
- [x] Deleted non-tx duplicate validators (`validate_federation_onchain_mint_quote_allocation`, `require_prior_applied_{mint_quote,mint_quotes,quote_operation}`), extracted `flush_pending_batch` (7→1) and `commit_batch_tx` (3→1).
- [x] Extracted ~920 LOC of `#[cfg(feature = "federation-bark")]` apply/observation/recovery code out of `application.rs` into `crates/cdk/src/mint/federation/bark/mod.rs` (`application.rs`: 4,983 → 3,281 LOC).
- [x] Decomposed 1,545-LOC `validate_federation_bark_operation_submission` (`projection.rs`) into a short dispatcher + 7 focused workflow validators with shared `load_accepted_bark_plan` (replacing 14 copies) and `FederationBarkOperation::evidence_certificate`.
- [x] Moved `federation_restore_share_matches_output`, `federation_blind_signature_from_share`, and `federation_signature_share_to_blind_signature` out of `crates/cdk/src/mint/mod.rs` into `mint/federation/helpers.rs`.

### M2.2 — Unify `KVStoreDatabase` & `KVStoreTransaction` Reads (`KvRead`)
- [x] Introduced internal `KvRead` trait + `DbKvReader`/`TxKvReader` adapters in `crates/cdk-common/src/federation/state_table.rs`.
- [x] Collapsed duplicated `read_*_kv` / `load_*_kv` pairs across `state_table.rs`, `transaction_proposal.rs`, `chain_observation.rs`, and `address_allocation.rs` (−273 LOC).

### M2.3 — Factor SQL Persistence Helpers & Split `journal.rs` (4,046 LOC)
- [x] Added `SQLMintDatabase::conn(&self)` replacing all 58 `self.pool.get().await.map_err(...)` blocks across `cdk-sql-common/src/mint/federation/`.
- [x] Extracted `sql_i64`, `optional_u64_row`, `decode_json_column`, `decode_checked_row_{1,2}` (eliminating 8 DKG row decoders & 10 `*_conflict_error` formatters in `federation.rs`), `boundary_digest_at` (eliminating 3 copies), `insert_dkg_setup_message`, and `const fn as_str()` on 7 domain enums (eliminating all 11 manual `*_to_str`/`*_label` helpers).
- [x] Split 4,046-LOC `crates/cdk-sql-common/src/mint/federation/journal.rs` into `journal.rs` (~1,835 LOC), `checkpoint.rs` (~1,095 LOC), `retention.rs` (~870 LOC), and `aleph_bft.rs` (~120 LOC), and moved DKG sequence watermark queries into `dkg.rs`.

### M2.4 — Deduplicate & Split `cdk::wallet::federation` & Clean Up `cdk-fed-tui`
- [x] Introduced generic `collect_threshold_response<R, T, ...>` in `crates/cdk/src/wallet/federation/quorum.rs`, replacing all 7 `collect_*_responses` methods and eliminating double/triple aggregation in `get_mint_quote_status` and `post_check_state`.
- [x] Extracted shared `aggregate_melt_change_signatures`, added `From` conversions between `FederatedMintConnectorConfig` and `FederationConnectorPolicy`, added `FederatedMintConnectorBuilder`, and split 3,061-LOC `wallet/federation.rs` into `wallet/federation/{mod,connector,quorum,shares,quotes,keysets}.rs`.
- [x] Cleaned up `cdk-fed-tui` & `cdk-cli`: unified `spawn_onchain_mint`/`spawn_bolt11_mint` (`spawn_mint`) and melt confirmation (`confirm_melt_quote`) in `wallet.rs`; extracted `start_monitors` in `main.rs`; parsed `MintInfo` & `KeysetResponse` once as typed structs in `telemetry.rs` (merging `advertised_{mint,melt}_methods`); replaced duplicate `unix_time()` with `cdk_common::util::unix_time`; moved `FederationSource::from_config_file` into `FederationRegistry`; fixed `register_join` inspect-before-import flow (**BUG-04**).

### M2.5 — Split & Deduplicate `cdk-common::federation::transport.rs` & Root `federation.rs`
- [x] Split 7,174-LOC `transport.rs` into `transport/{envelope,frost_signing,custody,checkpoint,dkg,status,consensus,tests}.rs` (+ thin facade).
- [x] Added generic `FederationFrostBatch<T>` + `FrostBatchScopeValidator` + `decode_frost_batch_response` + `decode_abort_binding` + unified `decode_custody_scope`/`validate_custody_context` across ordinary FROST and VirtualMuSig2/ThresholdDh.
- [x] Split 3,919-LOC `federation.rs` into `federation/{error,redaction,tests}.rs` (+ 356-LOC facade) and collapsed 14 redundant `FederationError` variants into `VersionMismatch`, `TooLarge`, `FederationIdMismatch`, and `InvalidSignature`.

> **Compaction Gate 2:** After Milestone 2 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 3 — Federation Node, HTTP Server, Daemon/CLI & Iroh Cleanup

**Goal:** Cleanly organize `cdk-federation`, make `cdk-axum` a thin HTTP adapter, consolidate `cdk-mintd`'s 26 flat files, and clean up `cdk-iroh`.

### M3.1 — Deduplicate `cdk-federation` Core Engines
- [x] `consensus/operation_pipeline.rs`: unified `submit_envelope_group` and `submit_envelope_inner` into slice-based 2-phase `submit_envelopes_inner` + `admit_envelopes_two_phase` with `PreparedSubmission` and scoped pending-op rollback; unified `persist_finalization`/`persist_catch_up` via `write_finalized_entries_tx`.
- [x] `network/peer_client.rs` & `node/runtime.rs`: added `try_acquire_outbound_permit`, `post_dkg_request<P>` (9 methods), `post_signed_request_response<P, R>` (14+ methods), `post_frost_signing_ack` + `validate_frost_signing_ack` (3 copies), and cached `FederationNodeRuntime::peer_client()` reused across all 6 production sites.
- [x] `custody/frost_signing.rs`: delegated `validate_cdk_authorization` to `validate_cdk_batch_authorization`, extracted `retry_once_on_transport_error` (6 copies), `fan_out_best_effort_abort`, `notify_remote_aggregate_members`, `record_local_batch_aggregate`, and `remote_signer_members`.
- [x] Deduplicated `dkg/persistence.rs` (10→2 helpers passing actual `FederationRestMessageKind`), `sync/checkpoint_manager.rs` (`persist_signed_checkpoint_candidate`), `payments/observation.rs` & `node/mint_state.rs` (shared `expected_deposit_script`, `local_descriptor_wallet`, Swap/Melt admission, `drain_broadcast_batch`, `advance_eligible_quote`), `setup/` (`write_json_file`, `send_once`, `url_policy_for_url`), and `sync/sync_config.rs` (`RetryBackoffMap<K>`, `exponential_backoff_delay`, `current_epoch_millis`).

### M3.2 — Reorganize `cdk-federation/src/` & Collapse God-Object Pass-Throughs
- [x] Reorganized all 34 flat files under `crates/cdk-federation/src/` into 8 domain modules (`consensus/`, `sync/`, `dkg/`, `custody/`, `payments/`, `node/`, `network/`, `setup/`); removed wildcard `pub use self::*` and inline business logic from `lib.rs` (561 → 220 LOC).
- [x] Decomposed 489-LOC `create_federation_runtime_state_with_wallet` (`node/bootstrap.rs`) into `open_local_custody_runtimes`, `recover_consensus_from_checkpoint_or_genesis`, and `recover_pending_aleph_bft_operations`; deleted 1,627-LOC `state.rs` (split into `dkg/admission.rs` + `node/{alerts,notifications,retry,sync_state,state_tests}.rs`); removed 6 dead pass-through wrappers from `node/mint_state.rs`.
- [x] Relocated misplaced inline test blocks (`custody/frost_signing/tests.rs`, `node/state_tests.rs`).

### M3.3 — Thin `cdk-axum/src/federation` HTTP Layer
- [x] Moved journal/state-transfer/backup pagination & byte-fitting (`sync/catch_up_pages.rs`), DKG ingress/sealing (`dkg/persistence.rs`), Bark/wallet operator logic (`custody/operator.rs`), and status/Prometheus aggregation (`node/status.rs`) into `cdk-federation` (shrinking `cdk-axum/src/federation/*.rs` from 4,373 → 1,945 LOC, −56%).
- [x] Extracted `sign_federation_response`, `handle_signed_custody_request` (`CustodyRouteContext`), `handle_dkg_request` (`DkgRouteContext`), and `handle_operator_request`; unified error mapping and replaced silent `let _ = error;` in `bark_secret_routes.rs` with redacted `tracing::warn!`.
- [x] Removed `pub(crate) use cdk_federation::*;` (`cdk-axum/src/federation.rs`) and all 15 `cdk_federation` re-exports from `cdk-axum/src/lib.rs`; extracted `SetupRequestContext` (`FromRequestParts`) in `setup.rs` and relocated its 741 inline test lines to `crates/cdk-axum/tests/federation_setup.rs`.

### M3.4 — Consolidate `cdk-mintd` Federation Files, CLI/Config & Operator Client
- [x] Consolidated all 18 flat federation files (+ 7 test subdirs), `cli.rs` federation args (−1,646 LOC), `config.rs` federation structs (−439 LOC), and `lib.rs` federation dispatch/transport/startup tests (−1,479 LOC) into `crates/cdk-mintd/src/federation/` (preserving public `cdk_mintd::{cli,config}` re-exports).
- [x] Ungated `federation/operator.rs`, added `FederationOperatorClient::post_signed`, deleted `initial_status_sequence` & `initial_smoke_sequence`, unified config loading (`load_configs`) and DB opening (`open_configured_mint_database`), used `open_setup_database` consistently in `setup_command.rs`, deduplicated `dkg_status.rs` branches, and flattened shared Clap args (`FederationConfigArgs`, `FederationTargetMemberArgs`, `FederationQueryMembersArgs`).
- [x] Kept test-only `setup_fixture.rs` and `smoke.rs` strictly gated behind `federation-test-utils` and verified standalone, `federation`-only, and full-feature `cdk-mintd` builds.

### M3.5 — Clean Up `cdk-iroh` Internals
- [x] Introduced `Arc<ServerContext>` in `server.rs`, eliminating the 14-arg `serve_connection`, 13-arg `serve_stream`, and both `#[allow(clippy::too_many_arguments)]` attributes; deduplicated `HOP_BY_HOP_HEADERS` & `is_websocket_upgrade`.
- [x] Replaced `OnceCell<IrohNode>` self-dial workaround with `OnceCell<Endpoint>` (`dial_endpoint` in `node.rs`), added field/reason debug diagnostics to `validate_config`, added `tracing::debug!` before redacted error mappings (`node.rs`, `client.rs`, `pool.rs`, `server.rs`), and deduplicated `lookup_ip` (`android_dns.rs`), `post_encoded_raw` (`client.rs`), and `classify_http_scheme` (`transport.rs`).

> **Compaction Gate 3:** After Milestone 3 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 4 — Custody Crates Cleanup: FROST, Bitcoin Wallet/BDK & Bark

**Goal:** Eliminate duplication and architectural bloat across `cdk-frost*`, `cdk-bitcoin-wallet`, `cdk-bdk`, `cdk-federation-bark`, and `cdk-bark`.

### M4.1 — Deduplicate `cdk-frost`
- [x] `key_manager/`: split `ParticipantKeyManager` impls into `key_manager/{mod,ordinary,virtual_musig,threshold_dh}.rs`, unifying single & batch paths, session-validation helpers, AAD helpers, and Taproot public-package tweaks.
- [x] `session_redb.rs` & `nonce_redb.rs`: extracted tx-scoped helpers (`activate_in_tx`, `cas_in_tx`, `insert_record_in_tx`) and merged `RedbNonceStore::open` table init into one transaction.
- [x] `nonce.rs` & `protocol.rs`: unified generic `Reservation<R>`, `SessionLifecycle`, `SessionTombstone<K, L>`, `RecordCommonWire`, and `impl_durable_nonce_store!` / `impl_durable_protocol_store!` macros, eliminating forwarding boilerplate.
- [x] Deduplicated `lagrange_coefficient`, `random_nonzero_scalar`, `frost_identifier`, `DkgSecretState`, `wire::Reader`, `canonical::derive_*`, `virtual_musig` partial context, and `ApplicationRegistration::{update_hash, encode_into}`.

### M4.2 — Consolidate FROST & Bitcoin Wallet/BDK Boundaries
- [x] Folded `cdk-frost-bip32` and `cdk-frost-bark` into feature-gated `cdk-frost::{bip32, bark}` modules (verified with `python3 scripts/check_standalone_api.py`); deleted duplicated `derive_cdk_onchain_script` in `cdk-common/src/federation/frost_config.rs` and deduplicated `FederationFrostApplicationConfig` / `FederationFrostExtensionApplicationConfig`.
- [x] Split `cdk-bitcoin-wallet::Error` from `cdk-bdk::Error` (removed `cdk-common`, `uuid`, and `payment-adapter` from `cdk-bitcoin-wallet`, re-exported `cdk_bitcoin_wallet::Error as WalletError` from `cdk-bdk`); removed redundant `FederatedDescriptorWallet*` aliases and unified `WalletKeychain` and confirmation structs.
- [x] Unified 3× broadcast error classifiers (`bitcoin_rpc.rs`, `electrum.rs`, `esplora.rs`) into `chain/mod.rs` and deduplicated `wallet_engine.rs` helpers.
- [x] Cleaned up `cdk-bdk`: used `BdkWalletEngine::apply_accepted_transaction`, unified broadcast/recovery helpers, used `fail_send_intents` in `process_ready_intents`, added `CdkBdk::from_config(CdkBdkConfig)` (preserving `CdkBdk::new`), trimmed redundant `.map_err(Error::from)` and `fee.rs` duplicates, and extracted inline tests into `crates/cdk-bdk/src/{tests.rs, storage/tests.rs}`.

### M4.3 — Deduplicate & Split `cdk-federation-bark`
- [x] Deduplicated `FederationBarkExternalId::derive_*` (4→1), added `federation_bark_artifact`/`federation_bark_digest` and `FederationBarkSendRevocationResult::{encode, decode}` in `encoding.rs`.
- [x] Extracted shared `validate_plan_input_mutations` (4→1) and `validate_transition_header_common` (3→1) in `validation.rs`; merged duplicated `RevocationCompleted`/`RefreshCompleted` and certificate-binding validation arms.
- [x] Wrapped `FederationFrostExtensionApplicationConfig` + public keys inside `FederationBarkFrostApplicationConfig` with accessor methods (matching `recovery_config.rs`), unified `FederationBarkAuthorizationAdapter<P>` + `encode_setup_extension`/`decode_setup_extension`, and deduplicated `validate_receive_core_fields`.
- [x] Split 3,860-LOC `operation.rs` into `operation/{mod,ids,receive,plan,transition,authorization,envelope,tests}.rs`.

### M4.4 — Collapse `cdk-bark`'s 3 Parallel Layers Into 2 & Decompose God Files
- [x] Collapsed Layer 2 (`maintenance.rs`, `node/maintenance.rs`, `recovery_driver.rs`, `FederatedBarkRecoveryHost`) onto `IndexedBarkProjection` + shared `node` primitives; deleted snapshot-cloning `federation_bark_{ready,recovery}_projection`, `bark_action_phase_is_terminal`, and duplicated `custody_authorization_operation_id` / `next_observation_epoch` helpers.
- [x] Unified `custody.rs` `activate_*` (5→1 `activate_plan`) and `CustodySessionRegistry::{find_unique, find_unique_mut}`, `runtime.rs` `accepted_*_plan` (5→1 `accepted_plan` + `accepted_transition`), `classify_*_error` (3→1 `classify_custody_error`), and `advance_attempt_inner`; replaced manual signer-set `.take(threshold)` loops across `cdk-bark` and `cdk` with `federation_bark_signer_set_for_attempt(..., 1)` and unified `submit_bark_signing_retry`; gave `cdk-bark::Error` (`Copy`) structured redacted `reason` context on `ReceiveClaimPlanInvalid` and `InvalidArtifact`.
- [x] Replaced bespoke binary trailer packing/parsing in `custody.rs` & `signing_validation.rs` with typed `CustodyRequestTranscript`; introduced `SigningValidationContext<'a>` eliminating all production `#[allow(clippy::too_many_arguments)]` in `signing_validation/mod.rs`; unified `validate_htlc_arkoor_spend`.
- [x] Decomposed `runtime.rs` (2,989 → 1,376 LOC, moving codecs into `runtime/codec/{mod,send,receive,maintenance}.rs`), split `advance_federated_bark_mint_quote_inner` & `advance_federated_bark_melt_quote_inner` (`OutgoingSendContext` + phase handlers), split `signing_validation.rs` (3,457 LOC) into `signing_validation/{mod,transcript,tests}.rs`, and separated `secret_store.rs` into `secret_store/{mod,evidence}.rs`.

> **Compaction Gate 4:** After Milestone 4 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 5 — Cut-Through Architectural Simplifications & Test Suite Refactoring

**Goal:** Finish high-leverage cut-through simplifications, enforce clean wallet vs server crate boundaries, relocate misplaced tests out of `cdk-axum`, and shrink test suite boilerplate.

### M5.1 — Separate Wallet-Only Federation Types & Decouple Bark From Core SQL
- [x] Added additive `federation-wallet` feature in `cdk-common` and `cdk`, switched `cdk-cli`, `cdk-ffi`, and `cdk-fed-tui` onto `federation-wallet` (verified zero `cdk-frost`, `frost-*`, `cdk-federation-bark`, or `cdk-signatory` in wallet dependency trees, with `check_standalone_api.py` passing).
- [x] Moved Bark projection domain validation/state transitions out of `cdk-sql-common/src/mint/federation/bark_projection.rs` (-635 LOC) into `crates/cdk-federation-bark/src/projection_engine.rs` (`FederationBarkProjectionStorage` trait); replaced hardcoded `federation_bark_*` tables and `"cdk_bark"` KV namespace in core SQL `retention.rs` with `crates/cdk-sql-common/src/mint/federation/extensions.rs` (`FEDERATION_SQL_EXTENSIONS`); replaced `FederationError::BarkStateInvalid` with backend-agnostic `FederationError::ApplicationStateInvalid { application, reason }` and converted `FederationLatencyBackend` / `FederationLatencyPhase` into `&'static str` newtypes (moving backend labels into `cdk-bark` and `cdk-federation`).

### M5.2 — Cut-Through Domain Simplifications
- [x] Unified dual in-memory + KV projection engines (`state_table.rs`, `address_allocation.rs`, `chain_observation.rs`, `transaction_proposal.rs`).
- [x] Refactored `FederationBarkActionPlan` into 10 shared header fields + typed 5-variant `payload: FederationBarkActionPlanPayload` with read accessors across `cdk-federation-bark`, `cdk`, `cdk-bark`, `cdk-federation`, and `cdk-axum`.
- [x] Replaced all 7 manual string-keyed `FederationMaterializedStateRow` encoders/decoders in `cdk/src/mint/federation/{state_transfer,state_install}.rs` with `#[derive(Serialize, Deserialize)]` typed records serialized into `"payload_json"`.
- [x] Replaced the 608-LOC hand-rolled `CanonicalJsonSerializer` in `crates/cdk-common/src/federation/canonical.rs` (-628 LOC) with `serde_json::to_value` + `value.sort_all_objects()` + `serde_json::to_vec`.

### M5.3 — Relocate ~37.4k LOC of Misplaced Tests Out of `cdk-axum`
- [x] Extracted shared non-HTTP federation fixtures into `crates/cdk-common/src/federation/test_support.rs` (`TestFederationBuilder`) and `crates/cdk-federation/src/test_support/` (gated on `test-utils`), collapsing all 8 `transport_config*` builders onto `TestFederationBuilder` and exposing thin `#[cfg(all(feature = "federation", feature = "integration-tests"))]` test router helpers in `cdk-axum`.
- [x] Relocated 8 pure `FederationNode` test suites (72 tests: 70 active + 2 ignored benchmarks) from `cdk-axum` into `crates/cdk-federation/tests/federation_node.rs` (`tests/node/`).
- [x] Relocated 16 multi-member router/E2E suites (228 tests: 225 active + 3 ignored stress/benchmarks) + `RouterFederationTransportRegistry` into `crates/cdk-integration-tests/tests/federation.rs` (`tests/federation/`, gated on `required-features = ["federation"]`), leaving only the 7 true HTTP route test suites (73 tests, 4,292 LOC — down from 41,717 LOC, −89.7%) in `cdk-axum` with exact 373-test parity (73 + 72 + 228 = 373).

### M5.4 — Consolidate Federation Test Harnesses & Trim Test Duplication
- [x] Switched `cdk/src/mint/federation/tests.rs` `runtime_configs_for_members` onto `TestFederationBuilder` and consolidated all 6 `impl MintPayment` test doubles (`BackendAgnosticPaymentProcessor`, `QuoteCountingBackendAgnosticPaymentProcessor`, `CountingBackendAgnosticPaymentProcessor`, `ReserveCheckingPaymentProcessor`, `OrderedIncomingPaymentProcessor`, `ParityPaymentProcessor`) into one configurable `MockMintPayment`.
- [x] Split 5,385-LOC `cdk/src/mint/federation/tests/melt.rs` into `melt/{mod,quotes,rejections,settlement,internal_and_onchain}.rs` with shared `FederationMeltTestHarness` and `assert_melt_rejected_before_state_changes` helper (preserving all 50 melt / 206 total `mint::federation` tests), and decomposed the mega-tests in `melt/internal_and_onchain.rs` and `replay_window.rs` into focused helpers.

### M5.5 — Final Workspace Verification & Sign-Off
- [x] Verified `cargo fmt --all -- --check`, `typos crates/ docs/federation-cleanup-plan.md`, `python3 scripts/check_standalone_api.py`, `cargo clippy -- -D warnings` across 19 crate configurations (default + federation + wallet-only features), and 2,145 passing tests across all federation crates (note: `wasm32-unknown-unknown` stdlib is not installed in this Nix shell, so `cargo check -p cdk --no-default-features --features "wallet federation-wallet"` was verified instead).
- [x] Measured final federation LOC vs baseline `91dd05ffb`, backfilled M4 commit `b5f57dedd`, updated all ledgers in this document, and committed final Milestone 5 sign-off.
