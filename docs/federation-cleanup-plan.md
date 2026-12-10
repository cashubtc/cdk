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
cargo test -p cdk-frost && cargo test -p cdk-frost-bip32 && cargo test -p cdk-frost-bark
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
| **M1** | **M1.1** | Confirm & fix real product bugs and dependency/test hazards | `[ ]` | — |
| **M1** | **M1.2** | Consolidate shared low-level primitives, macros, hex serde & FIFO cache | `[ ]` | — |
| **M1** | **M1.3** | Delete dead-in-production code & speculative micro-files | `[ ]` | — |
| **M2** | **M2.1** | Unify mint batch/single apply & extract Bark logic from `application.rs` / `projection.rs` | `[ ]` | — |
| **M2** | **M2.2** | Unify `KVStoreDatabase` / `KVStoreTransaction` reads via `KvRead` trait | `[ ]` | — |
| **M2** | **M2.3** | Factor `cdk-sql-common` helpers & split `journal.rs` (4,046 LOC) | `[ ]` | — |
| **M2** | **M2.4** | Deduplicate & split `cdk::wallet::federation` & clean up `cdk-fed-tui` | `[ ]` | — |
| **M2** | **M2.5** | Split & deduplicate `cdk-common::federation::transport.rs`, `error.rs`, `redaction.rs` | `[ ]` | — |
| **M3** | **M3.1** | Deduplicate `cdk-federation` engines (`operation_pipeline`, `peer_client`, `frost_signing`, `dkg_persistence`, `checkpoint_manager`, `payment_observation`, `setup`) | `[ ]` | — |
| **M3** | **M3.2** | Reorganize `cdk-federation/src/` into domain modules & collapse pass-through layers | `[ ]` | — |
| **M3** | **M3.3** | Thin `cdk-axum/src/federation` routes, unify error mapping & remove wildcard re-exports | `[ ]` | — |
| **M3** | **M3.4** | Consolidate `cdk-mintd` flat federation files, CLI/config sprawl & operator client | `[ ]` | — |
| **M3** | **M3.5** | Clean up `cdk-iroh` internals (context struct, self-dial, error reasons, dedup) | `[ ]` | — |
| **M4** | **M4.1** | Deduplicate `cdk-frost` (`key_manager`, `session_redb`, `nonce`/`protocol`, crypto helpers) | `[ ]` | — |
| **M4** | **M4.2** | Consolidate FROST & Bitcoin wallet/BDK boundaries, errors & broadcast/PSBT pipelines | `[ ]` | — |
| **M4** | **M4.3** | Deduplicate & split `cdk-federation-bark` (`operation.rs`, `validation.rs`, `config.rs`) | `[ ]` | — |
| **M4** | **M4.4** | Collapse `cdk-bark`'s 3 parallel layers into 2, deduplicate custody/runtime/signing & split god functions | `[ ]` | — |
| **M5** | **M5.1** | Separate wallet-shared federation types in `cdk-common` & decouple Bark from core SQL | `[ ]` | — |
| **M5** | **M5.2** | Cut-through domain simplifications (ProjectionStore, typed Bark plan, typed state-transfer, canonical benchmark) | `[ ]` | — |
| **M5** | **M5.3** | Relocate ~34k LOC of misplaced non-HTTP tests out of `cdk-axum` | `[ ]` | — |
| **M5** | **M5.4** | Consolidate federation test harnesses, mocks & table-driven suites | `[ ]` | — |
| **M5** | **M5.5** | Final workspace verification, clippy/fmt/WASM/standalone API check & sign-off | `[ ]` | — |

---

## Confirmed Real Product Bugs Fixed

*(Populated only with real production bugs confirmed via code inspection/reproduction and verified with tests.)*

| Bug ID | Milestone | Location | Root Cause & Impact | Fix & Regression Test | Commit |
|---|---|---|---|---|---|
| *(none yet)* | — | — | — | — | — |

---

## Milestone Progress & LOC Ledger

| Milestone | Status | Net Lines Changed (`git diff --shortstat`) | Confirmed Bugs Fixed | Verification Summary | Commit |
|---|---|---|---|---|---|
| **Plan** | `[x]` | Plan created | 0 | Baseline committed | *(pending)* |
| **M1** | `[ ]` | — | — | — | — |
| **M2** | `[ ]` | — | — | — | — |
| **M3** | `[ ]` | — | — | — | — |
| **M4** | `[ ]` | — | — | — | — |
| **M5** | `[ ]` | — | — | — | — |

---

## Milestone 1 — Confirmed Product Bugs, Shared Primitives & Dead Code Sweep

**Goal:** Eliminate confirmed real production bugs, remove dead-in-production code and speculative abstractions, and introduce shared low-level primitives that Milestones 2–5 build upon.

### M1.1 — Confirm & Fix Real Product Bugs and Dependency/Test Hazards
- [ ] **BUG-CAND-1 (`cdk-bark/src/recovery_driver.rs:122-282, 429, 718`):** Confirm and fix $O(N \cdot \text{DB})$ full-table SQL reload of all 6 Bark projection tables inside the per-entry replay loop of `reconcile_from`. Load snapshot/index once (or refresh only when mutated) and add a regression test counting replay-projection loads.
- [ ] **BUG-CAND-2 (`cdk-federation/src/dkg_persistence.rs:33`):** Confirm whether `persist_dkg_sequence` hardcoding `FederationRestMessageKind::DkgCommitment` corrupts/collides sequence watermarks across DKG message kinds (`DkgReveal`, `DkgSecretShare`, `DkgTranscriptSignature`, `DkgActivation`). Fix to pass the actual `FederationRestMessageKind` and add a regression test.
- [ ] **BUG-CAND-3 (`cdk-bark/src/node/incoming.rs:132-136`):** Confirm off-by-one locator allocation (`max_locator_index().unwrap_or(0).checked_add(1)` skipping index `0` vs `next_bark_locator_index` returning `0`). Replace with `next_bark_locator_index` and add a regression test.
- [ ] **BUG-CAND-4 (`cdk-iroh/src/server.rs:183, 238, 688` & `client.rs:206`):** Confirm asymmetric RAII `active_connections` gauge increment (can leak count if `serve_connection` is cancelled/dropped before creating `ConnectionActivity`) and missing `timeouts` increment on `ShutdownTimeout`. Construct `ConnectionActivity` at accept time and record `ShutdownTimeout` metric.
- [ ] **BUG-CAND-5 (`cdk-common/src/federation/canonical.rs:643`, `federation.rs:1501` & `cdk-sql-common/src/mint/federation/journal.rs`):** Audit unchecked `as u32` length-prefix casts and inconsistent `as i64` SQL casts; replace with checked conversions where silent truncation/wrapping is possible.
- [ ] **Workspace dependency & test hygiene:**
  - Remove unused `bdk_bitcoind_rpc = "0.22.0"` (compiling alongside `0.21.0` in `cdk-bitcoin-wallet`), `bdk_esplora`, and `bdk_electrum` from `crates/cdk-bdk/Cargo.toml` (keep `bdk_bitcoind_rpc = "0.21.0"` as dev-dep only if needed by regtest).
  - Remove unused `dep:cdk-bdk` from `crates/cdk-federation/Cargo.toml` and `crates/cdk-frost-bip32/Cargo.toml` (import directly from `cdk-bitcoin-wallet`).
  - Fix mis-gated `#[cfg(all(test, feature = "federation-bdk"))]` in `crates/cdk-federation/src/state.rs:1281` so the 7 core non-BDK unit tests run under plain `cargo test -p cdk-federation`.
  - Delete accidental merge-duplicated `mod transport_tests` (8 verbatim duplicate tests) in `crates/cdk-bitcoin-wallet/src/chain/bitcoin_rpc.rs:1350-1562`.
  - Remove `tmp.keep()` `/tmp` directory leaks in `crates/cdk-bdk/src/send/service.rs:1150` and `crates/cdk-bdk/src/recovery.rs:675`.

### M1.2 — Consolidate Shared Low-Level Primitives, Macros & Caches
- [ ] Parameterize `impl_fixed_bytes!` (`crates/cdk-common/src/federation/canonical.rs:653`) to support length `$len`, `const fn`, doc attributes, and optional non-zero validation; migrate `setup_hash_type!` (`setup/mod.rs:90`), `canonical_hash_id!` (`transaction_proposal.rs:70`), `bark_hash_type!` + `FederationBarkVtxoId` (`cdk-federation-bark/src/operation.rs:139-281`), and the 5 hand-rolled fixed-byte newtypes (`FederationRecoveryBarrierId`, `FederationFrostApplicationId`, `FederationSetupCorrelationNonce`, `FederationSetupSignature`, `FederationSetupInvitationCapability`).
- [ ] Extract shared hex/byte/point serde helper modules (eliminating the 7 copy-pasted inline `mod` blocks across `frost_config.rs`, `cdk-federation-bark/src/{config,operation,secret,recovery}.rs`, and fixing `AGENTS.md` inline-`mod` violations).
- [ ] Unify length-prefixed transcript hashing (`append_hash_bytes` / `append_bytes` / `domain_hash`) into explicit `u32`-prefixed and `u64`-prefixed helpers in `cdk-common::federation::canonical` (preserving exact wire hashes & golden vectors), and move `From<&FederatedKeyset> for KeySet`/`KeySetInfo` + `immutable_terms_match` into `cdk-common` (removing duplicates in `cdk/src/mint/keysets/mod.rs` and `cdk/src/wallet/federation/validation.rs`).
- [ ] Introduce a small generic `BoundedFifoMap<K, V>` and migrate `FederationSignatureShareCache`, `FederationVerifiedOperationCache`, and `RetainedMeltChangeOutputs`; move `FederationSignatureShareCache` off the process-global raw-pointer `OnceLock` (`application.rs:84-149`) onto `Mint` / `FederationRuntimeConfig`.

### M1.3 — Delete Dead-in-Production Code & Speculative Abstractions
- [ ] Delete the 4 dead 3-line re-export stub files in `crates/cdk-bdk/src/{chain,error,federation,wallet_engine}.rs` and move misplaced `pub mod wallet_engine;` in `cdk-bdk/src/lib.rs:127`.
- [ ] Collapse speculative abstractions in `crates/cdk-bdk`: simplify single-variant `ReceiveIntent<S>` typestate (`receive/receive_intent/`), delete unused `ReplaceState<SendIntentState>` (`storage/mod.rs:237`), test-only `create_send_intent_if_absent` (`storage/send.rs:19`), and unused `SendBatch<Built>` / `compensation.rs` scaffolding; merge tiny 9–35 line files into clean modules.
- [ ] Delete the 474-LOC dead-in-production legacy AlephBFT single-message pump (`crates/cdk-federation/src/aleph_bft_network.rs:409-499, 1160-1557`) and migrate the `cdk-axum/src/federation/tests/operations.rs` callers onto the real production batched pump.

> **Compaction Gate 1:** After Milestone 1 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 2 — Core Domain, SQL Persistence & Mint/Wallet Deduplication

**Goal:** Eliminate the largest intra-crate duplication hotspots in `cdk::mint::federation`, `cdk::wallet::federation`, `cdk-sql-common`, `cdk-common::federation`, and `cdk-fed-tui`.

### M2.1 — Unify Mint Federation Batch & Single-Op Apply + Extract Bark Logic
- [ ] Unify `apply_prepared_batch_entry_in_tx` (`application.rs:2247-2756`) with single-op `apply_federation_{swap,mint,mint_quote,mint_quote_payment,melt_quote}` (`application.rs:3596-4508`) so single-op delegates through the transactional prepared path (checking `completed_swap` in `tx` to eliminate `NeedsSingleOpFallback`).
- [ ] Delete non-tx duplicate validators (`validate_federation_onchain_mint_quote_allocation`, `require_prior_applied_quote_operation`), extract `flush_pending_batch` (replacing 7 copies) and `commit_batch_tx` (replacing 3 copies), and deduplicate inline failpoints.
- [ ] Move the ~850 LOC of `#[cfg(feature = "federation-bark")]` apply/observation code out of `application.rs` into `crates/cdk/src/mint/federation/bark/`.
- [ ] Decompose the 1,545-LOC `validate_federation_bark_operation_submission` (`projection.rs:165-1710`) into per-workflow validators with shared `load_accepted_bark_plan`, `verify_reserved_vtxo_inputs`, and `FederationBarkOperation::evidence_certificate`.
- [ ] Move `federation_restore_share_matches_output` / `federation_blind_signature_from_share` / `federation_signature_share_to_blind_signature` out of `crates/cdk/src/mint/mod.rs:76-105` into `mint/federation/helpers.rs`.

### M2.2 — Unify `KVStoreDatabase` & `KVStoreTransaction` Reads (`KvRead`)
- [ ] Introduce an internal `KvRead` trait in `crates/cdk-common/src/federation/state_table.rs` implemented for both `KVStoreDatabase` and `KVStoreTransaction`.
- [ ] Collapse every duplicated `read_*_kv` / `load_*_kv` pair across `state_table.rs`, `transaction_proposal.rs`, `chain_observation.rs`, and `address_allocation.rs` (~450–550 LOC saved).

### M2.3 — Factor SQL Persistence Helpers & Split `journal.rs` (4,046 LOC)
- [ ] Add `SQLMintDatabase::conn(&self)` replacing all 58 `self.pool.get().await.map_err(...)` blocks across `cdk-sql-common/src/mint/federation/`.
- [ ] Extract `fetch_optional_u64`, generic `insert_immutable_json` (generalizing `frost_wallet.rs:7-40`), `decode_checked_json_row` (eliminating 8 DKG row decoders & 10 `*_conflict_error` formatters in `federation.rs`), `boundary_digest_at` (eliminating 3 copies in `journal.rs:1095-1260`), and `const fn as_str()` on domain enums (eliminating 12 manual `*_to_str`/`*_label` functions).
- [ ] Split `crates/cdk-sql-common/src/mint/federation/journal.rs` (4,046 LOC) into focused submodules: `config.rs`, `journal.rs`, `checkpoint.rs`, `retention.rs`, `aleph_bft.rs`; move DKG sequence watermark queries into `dkg.rs`.

### M2.4 — Deduplicate & Split `cdk::wallet::federation` & Clean Up `cdk-fed-tui`
- [ ] Introduce generic `collect_threshold_response<R, T, ...>` in `crates/cdk/src/wallet/federation.rs` replacing all 7 `collect_*_responses` methods (also fixing double-aggregation in `get_mint_quote_status` and `post_check_state`).
- [ ] Extract shared `aggregate_melt_change_signatures`, consolidate `FederatedMintConnectorConfig` / `FederationConnectorPolicy`, simplify the 10 constructors into a builder, and split 3,104-LOC `wallet/federation.rs` into `wallet/federation/{mod,connector,quorum,shares,quotes,keysets}.rs`.
- [ ] Clean up `cdk-fed-tui`: unify `spawn_onchain_mint`/`spawn_bolt11_mint` and melt confirmation paths in `wallet.rs`; extract `start_monitors` in `main.rs`; parse `MintInfo` & `KeysetResponse` once as typed structs in `telemetry.rs` (merging `advertised_{mint,melt}_methods`); dedupe `unix_time()`; move `FederationSource::from_config_file` into `FederationRegistry`; fix `register_join` inspect-before-import flow.

### M2.5 — Split & Deduplicate `cdk-common::federation::transport.rs` & Root `federation.rs`
- [ ] Split `transport.rs` (7,174 LOC) into `transport/{mod,envelope,frost_signing,custody,checkpoint,dkg,status,consensus}.rs`.
- [ ] Replace 6 FROST batch wrapper pairs + 4 copy-pasted batch `decode()` loops with generic `FederationFrostBatch<T>` / `BatchItem<T>` + `validate_frost_batch_scope`; share commitment/abort base structs between FROST and VirtualMuSig2; extract shared Schnorr sign/verify helper.
- [ ] Extract `FederationError` (`federation.rs:522-1494`) to `federation/error.rs`, collapsing redundant `TooLarge`/`VersionMismatch`/`FederationIdMismatch`/`Invalid*Signature` variants; extract operator redaction (`L348-519`) to `federation/redaction.rs`; move DKG/config/setup tests out of `federation.rs` into their owning submodules.

> **Compaction Gate 2:** After Milestone 2 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 3 — Federation Node, HTTP Server, Daemon/CLI & Iroh Cleanup

**Goal:** Cleanly organize `cdk-federation`, make `cdk-axum` a thin HTTP adapter, consolidate `cdk-mintd`'s 26 flat files, and clean up `cdk-iroh`.

### M3.1 — Deduplicate `cdk-federation` Core Engines
- [ ] `operation_pipeline.rs`: unify `submit_envelope_group` (364 LOC) and `submit_envelope_inner` (290 LOC) into one slice-based 2-phase submit helper with scoped pending-op rollback (eliminating ~28 manual rollback blocks).
- [ ] `peer_client.rs`: unify `http_post_with_timeout_and_admission` / `http_post_bounded_with_timeout`, extract `post_dkg_request<P>` (9 methods), `post_signed_request_response<P, R>` (14 methods), and `validate_frost_signing_ack` (3 copies); provide one shared `FederationNode::peer_client()` instead of 6 separate constructions with independent semaphores.
- [ ] `frost_signing.rs`: delegate `validate_cdk_authorization` to `validate_cdk_batch_authorization`, extract `retry_once_on_transport_error` (6 copies), unify single/batch aggregate notification dispatch & abort fan-out.
- [ ] Deduplicate `dkg_persistence.rs` (10→1 `persist_dkg_record` helper), `checkpoint_manager.rs` (shared scheduled/recovery capture helper), `payment_observation.rs` (shared `expected_deposit_script`, broadcast drain helper, unified `advance_one_{mint,melt}_quote`), `mint_state.rs` (wallet lookup & swap/melt admission), `setup/` (file writer via `setup/files.rs`, `get_once`/`post_once`, `url_policy_for`), and shared time/backoff helpers (`RetryBackoffMap<K>`).

### M3.2 — Reorganize `cdk-federation/src/` & Collapse God-Object Pass-Throughs
- [ ] Reorganize the 34 flat files under `crates/cdk-federation/src/` into cohesive domain modules: `consensus/`, `sync/`, `dkg/`, `custody/`, `payments/`, `node/`, `network/`, `setup/`; remove wildcard `pub use self::*` re-exports in `lib.rs` and move business helpers out of `lib.rs`.
- [ ] Collapse 3–4 layer `FederationNode` pass-through wrappers (`mint_state.rs:363-895`) and align workflow ownership with `runtime_components.rs`; merge `bootstrap.rs`'s intermediate `FederationRuntimeState` into `construction.rs` and decompose 489-LOC `create_federation_runtime_state_with_wallet`; split 1,627-LOC `state.rs` junk drawer.
- [ ] Relocate misplaced inline test blocks (`frost_signing.rs:96-630`, `state.rs:847-887`) to module ends / dedicated `tests.rs` files; reduce `anyhow` usage in favor of typed `cdk::Error` / `thiserror` at module boundaries.

### M3.3 — Thin `cdk-axum/src/federation` HTTP Layer
- [ ] Move journal/state-transfer/backup pagination & byte-fitting (`catch_up_routes.rs`, `state_transfer_routes.rs`, `backup_routes.rs`), DKG persistence/sealing checks (`dkg_routes.rs`), Bark recovery address/retry (`operator_routes.rs`), and status/Prometheus aggregation (`status_routes.rs`) into `cdk-federation`.
- [ ] Extract generic signed-route handler helper + `sign_federation_response` (replacing 12 FROST/Bark custody handlers, 9 DKG handlers, 16 `new_signed` calls, and redundant `federation_runtime_config` calls); unify error mapping across all route files (fixing inconsistent `404`/`500`/`503` and silent `let _ = error;` in `bark_secret_routes.rs:262`).
- [ ] Remove `pub(crate) use cdk_federation::*;` (`cdk-axum/src/federation.rs:31`) and the 15 `cdk_federation` re-exports from `cdk-axum/src/lib.rs:34-49`; extract `SetupRequestContext` in `setup.rs` and move its 741 inline test lines to `cdk-axum/tests/`.

### M3.4 — Consolidate `cdk-mintd` Federation Files, CLI/Config & Operator Client
- [ ] Move the 17 flat `federation_*.rs` files + `cli.rs` federation args (`L473-2157`) + `config.rs` federation structs (`L1475-1915`) + `lib.rs` federation helpers/dispatch/tests into `crates/cdk-mintd/src/federation/`.
- [ ] Ungate `federation_operator.rs`, add `FederationOperatorClient::post_signed`, delete `initial_status_sequence` & `initial_smoke_sequence`, remove 7 duplicated config-loading blocks & 8 duplicated signed POST blocks, use `open_setup_database` consistently in `federation_setup_command.rs`, deduplicate `federation_dkg_status.rs` branches, and use `#[command(flatten)]` for shared operator Clap args.
- [ ] Extract test-only `federation_smoke.rs` (1,624 LOC) and `federation_setup.rs` (870 LOC) cleanly behind dedicated dev/test module or helper crate boundary so production `cdk-mintd` stays lean.

### M3.5 — Clean Up `cdk-iroh` Internals
- [ ] Introduce `Arc<ServerContext<S>>` in `server.rs` eliminating the 14-arg `serve_connection` and 13-arg `serve_stream` (`#[allow(clippy::too_many_arguments)]`); deduplicate `HOP_BY_HOP_HEADERS` & `is_websocket_upgrade`.
- [ ] Replace `OnceCell<IrohNode>` self-dial workaround with `OnceCell<Endpoint>` (`node.rs:25, 189-216`); add field/reason context to `validate_config` (`node.rs:252-279`); add `tracing::debug!` before redacted error mappings; deduplicate `lookup_ipv4`/`lookup_ipv6` (`android_dns.rs`), `post_json_raw`/`post_form_raw` (`client.rs`), and scheme dispatch (`transport.rs`).

> **Compaction Gate 3:** After Milestone 3 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 4 — Custody Crates Cleanup: FROST, Bitcoin Wallet/BDK & Bark

**Goal:** Eliminate duplication and architectural bloat across `cdk-frost*`, `cdk-bitcoin-wallet`, `cdk-bdk`, `cdk-federation-bark`, and `cdk-bark`.

### M4.1 — Deduplicate `cdk-frost`
- [ ] `key_manager.rs`: unify single & batch paths (`commit_nonce_for_derivation`/`commit_nonces_batch`, `sign_share`/`sign_shares_batch`), 4× session-validation blocks, 2× AAD helpers, and 3× Taproot public-package tweaks; split `ParticipantKeyManager` impls by protocol (`ordinary`, `virtual_musig`, `threshold_dh`).
- [ ] `session_redb.rs` & `nonce_redb.rs`: extract tx-scoped helpers (`activate_in_tx`, `cas_in_tx`, `insert_record_in_tx`) removing ~140 LOC of single/batch copy-paste; merge `RedbNonceStore::open` table init into one transaction.
- [ ] `nonce.rs` & `protocol.rs`: unify generic `Reservation<R>`, `SessionLifecycle`, `Tombstone`, shared `ProtocolRecordCommonWire`, drop `PartialShareWire`/`DhShareWire` in favor of `wire.rs`, and eliminate 48 forwarding boilerplate methods.
- [ ] Deduplicate `lagrange_coefficient` & `random_nonzero_scalar` (`threshold_dh.rs` vs `virtual_musig.rs`), `frost_identifier` (`dkg.rs` vs `canonical.rs`), `DkgRound{1,2}Secret`, `wire::Reader` in `dkg.rs`, `canonical::derive_*`, `virtual_musig` partial context, and 6× registration transcript encoding.

### M4.2 — Consolidate FROST & Bitcoin Wallet/BDK Boundaries
- [ ] Fold `cdk-frost-bip32` (338 prod LOC) and `cdk-frost-bark` (242 prod LOC) into feature-gated modules (e.g., `cdk-frost` behind `bip32`/`bark` or `cdk-federation-bark` for Bark) while verifying `python3 scripts/check_standalone_api.py`; delete duplicated `derive_cdk_onchain_script` in `cdk-common/src/federation/frost_config.rs:930-984` and deduplicate `FederationFrostApplicationConfig` / `FederationFrostExtensionApplicationConfig`.
- [ ] Split `cdk-bitcoin-wallet::Error` from `cdk-bdk::Error` (removing 22+ unused payment-adapter variants and `payment-adapter` feature from `cdk-bitcoin-wallet`); remove 5 redundant `FederatedDescriptorWallet*` aliases; unify the duplicate `External | Internal` keychain enums and `Federated*Confirmation` structs.
- [ ] Unify 3× broadcast error classifiers (`bitcoin_rpc.rs`, `electrum.rs`, `esplora.rs`) into `chain/mod.rs`; deduplicate `wallet_engine.rs` (`open_*_watch_only`, P2A anchor finder, Taproot verify loop, witness-strip check).
- [ ] Clean up `cdk-bdk`: replace 3× manual `apply_unconfirmed_txs` with `BdkWalletEngine::apply_accepted_transaction`; unify broadcast/recovery pipeline; use `fail_send_intents` in `process_ready_intents`; introduce `CdkBdkConfig` for 13-arg `CdkBdk::new`; remove redundant `.map_err(Error::from)` (~60x) and duplicate `PaymentTier`/`fee.rs` helpers; extract inline tests from `lib.rs` & `storage/mod.rs` to `tests.rs` files.

### M4.3 — Deduplicate & Split `cdk-federation-bark`
- [ ] Deduplicate `FederationBarkExternalId::derive_*` (4→1), `bark_artifact`/`bark_digest`, and move `send-revocation-result` binary codec into `encoding.rs`.
- [ ] Extract shared reserved-input verification (4 copies) and transition-header validation (3 copies) in `validation.rs`; merge duplicated `RevocationCompleted`/`RefreshCompleted` and certificate-binding validation arms in `operation.rs`.
- [ ] Wrap `FederationFrostExtensionApplicationConfig` inside `FederationBarkFrostApplicationConfig` (matching `recovery_config.rs`) and unify the two `ApplicationAuthorization` adapters; deduplicate shared fields/validation between `FederationBarkReceiveSecretBinding` and `FederationBarkReceiveIntent`.
- [ ] Split 3,991-LOC `operation.rs` into `operation/{ids,receive,plan,transition,authorization,envelope}.rs`.

### M4.4 — Collapse `cdk-bark`'s 3 Parallel Layers Into 2 & Decompose God Files
- [ ] Collapse Layer 2 (`maintenance.rs`, `recovery_driver.rs`) onto `IndexedBarkProjection` + shared `node` primitives; delete duplicated `accepted_custody_authorization`, `maintenance_entry`, `next_observation_epoch`, `maintenance_plan/transition`, `bark_action_phase_is_terminal`, and snapshot clones (`node/projection.rs:173,212`).
- [ ] Unify `custody.rs` `activate_*` (5→1), `runtime.rs` `accepted_*_plan` (5→1) & `classify_*_error` (3→1), signer-set selection (use `federation_bark_signer_set_for_attempt(config, 1)`), and signing-attempt retry submission; give `cdk-bark/src/error.rs` structured context instead of swallowing causes into `ReceiveClaimPlanInvalid`.
- [ ] Replace bespoke binary trailer packing/parsing in `custody.rs:1210-1317` & `signing_validation.rs:41-414` with a single typed `CustodyRequestTranscript` codec; introduce `SigningValidationContext` removing 10× `#[allow(clippy::too_many_arguments)]`; unify `validate_incoming_claim` & `validate_failed_send_revocation`.
- [ ] Decompose `runtime.rs` (2,989 LOC: move 1,414 LOC of transition codecs to `codec/`), split `advance_federated_bark_melt_quote_inner` (801 LOC) & `advance_federated_bark_mint_quote_inner` (454 LOC) by phase, move `signing_validation.rs`'s 1,772-LOC inline tests to `signing_validation/tests.rs`, and separate `EVIDENCE_ATTESTATIONS` out of `secret_store.rs`.

> **Compaction Gate 4:** After Milestone 4 passes all checks and is committed, report achievements and ask the user to run `/compact`.

---

## Milestone 5 — Cut-Through Architectural Simplifications & Test Suite Refactoring

**Goal:** Finish high-leverage cut-through simplifications, enforce clean wallet vs server crate boundaries, relocate misplaced tests out of `cdk-axum`, and shrink test suite boilerplate.

### M5.1 — Separate Wallet-Only Federation Types & Decouple Bark From Core SQL
- [ ] Introduce a minimal wallet-facing federation feature/module in `cdk-common` (`FederationConfig`, `MemberId`, `FederationId`, `FederationInvite`, `FederatedKeyset`, `ThresholdParams`) so `cdk-cli`, `cdk-ffi`, and `cdk-fed-tui` don't compile 30k+ LOC of server-only consensus/DKG/setup/KV engines; move server-only federation engines to `cdk-federation` (or `cdk-federation-core`).
- [ ] Move Bark projection domain validation/state transitions out of `cdk-sql-common/src/mint/federation/bark_projection.rs` (1,698 LOC) into `cdk-federation-bark`, keeping SQL thin; replace hardcoded `federation_bark_*` table names & `"cdk_bark"` KV namespace in core SQL `journal.rs:737-885` with an extension hook; remove `FederationError::BarkStateInvalid` and `FederationLatencyPhase::{Bark*,Bdk*}` from `cdk-common`.

### M5.2 — Cut-Through Domain Simplifications
- [ ] Unify dual in-memory + KV projection engines (`transaction_proposal.rs`, `chain_observation.rs`, `address_allocation.rs`) behind a single `ProjectionStore` trait (~1,500–2,000 prod LOC saved).
- [ ] Refactor `FederationBarkActionPlan` (19-field bag of overloaded optionals + JSON-stuffed `artifacts`) into a typed enum per action kind (~600–900 prod LOC saved).
- [ ] Replace manual string-keyed `FederationMaterializedStateRow` maps in `cdk/src/mint/federation/{state_transfer,state_install}.rs` with `#[derive(Serialize, Deserialize)]` typed records (~300–400 prod LOC saved).
- [ ] Benchmark `CanonicalJsonSerializer` (`canonical.rs:30-637`) vs `serde_json::to_value` + sorted keys + `to_vec`; if performance parity holds (given `EnvelopeCanonicalCache`), replace the 608-LOC hand-rolled serializer (~580 LOC saved).

### M5.3 — Relocate ~34k LOC of Misplaced Tests Out of `cdk-axum`
- [ ] Relocate the 15 non-HTTP `FederationNode` test files (~19.3k LOC) from `crates/cdk-axum/src/federation/tests/` to `crates/cdk-federation/tests/` operating directly on `FederationNode`.
- [ ] Relocate the 8 multi-member end-to-end protocol suites (~14.1k LOC) + `RouterFederationTransportRegistry` to `crates/cdk-integration-tests/tests/federation/` (or dedicated integration test target), keeping only the 6 HTTP route test suites (~3.9k LOC) in `cdk-axum`.

### M5.4 — Consolidate Federation Test Harnesses & Trim Test Duplication
- [ ] Introduce shared `TestFederationBuilder`, `MockMintPayment` (consolidating 6 copies ~880 LOC), and `MockTransport` (consolidating 7 copies) test fixtures, replacing 16× `generate_trusted_dealer_configs` and 8× `transport_config*` builders.
- [ ] Split 5,385-LOC `cdk/src/mint/federation/tests/melt.rs` into focused submodules with a `FederationTestHarness` and table-driven rejection tests; break up 400–818 LOC mega-tests (`replay_window.rs:1212-2029`, `melt.rs:9-412`); extract shared `cdk-common/src/federation/test_support.rs`.

### M5.5 — Final Workspace Verification & Sign-Off
- [ ] Run full workspace `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `python3 scripts/check_standalone_api.py`, `cargo check -p cdk --target wasm32-unknown-unknown`, and all federation unit & integration test suites.
- [ ] Measure final federation LOC vs baseline, update all ledgers in this document, and commit final sign-off.
