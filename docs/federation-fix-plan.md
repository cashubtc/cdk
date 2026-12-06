# Federation Integration Fix Implementation Plan

- **Branch:** `fix/federation-consensus-review`
- **Audit Baseline:** `3664379bf` (`bls-federation`)
- **Scope:** Confirmed critical and high-severity bugs and regressions across the CDK federation integration that can lead to loss of funds, custody compromise, consensus halts/forks, or bricked recovery/state transfer.

> [!IMPORTANT]
> **Disclosure & public hygiene (`AGENTS.md`):** Federation is currently undeployed (`docs/federation.md`), and this file is a working implementation plan for the local fixing campaign. Keep public commit messages, PR titles/bodies, and code comments high-level for security-sensitive items, and remove or scrub this working plan before opening a public PR if any finding affects deployed standalone components.

---

## Campaign Workflow

Execute this plan sequentially from **Part 1** → **Part 2** → **Part 3**.

For **every single item**:

1. **Reproduce first (local deployment / real entry point):** Confirm the finding against the real entry point (multi-member local `cdk-mintd` / `cdk-cli` deployment, `cdk-axum` multi-member live-session harness, or real crate integration harness) and record the failing reproduction output before modifying production code.
2. **Design the cleanest fix:** Fix the underlying invariant rather than patching symptoms. Preserve standalone CDK behavior (`scripts/check_standalone_api.py`), follow `AGENTS.md` lint/style rules (no production `.unwrap()`, `thiserror`, fully qualified `tracing::*`, `RUST_MIN_STACK=16777216`), and keep `cdk-ffi` in sync if any public `cdk` Wallet API changes.
3. **Implement fix + regression test:** Land the minimal clean fix together with deterministic regression test(s) exercising the real entry point (not a bypassed helper).
4. **Confirm locally:** Re-run the reproduction (local deployment / integration test) to verify the bug is resolved, plus affected crate tests and `cargo fmt --all -- --check` / `cargo clippy`.
5. **Update this plan & commit:** Check off the item's boxes, update the Status Tracker table with the commit SHA and verification notes, and create a focused conventional commit.
6. **Compact context between parts:**
   - **After finishing Part 1:** Stop, summarize Part 1 commits/status, and run **`/compact`** before starting Part 2.
   - **After finishing Part 2:** Stop, summarize Part 2 commits/status, and run **`/compact`** before starting Part 3.

### Local Deployment & Test Harnesses Reference

```bash
# 1. Local multi-member fake-wallet federation (4 members + cdk-cli)
just federation-test-configs /tmp/cdk-fed-fix
just federation-smoke /tmp/cdk-fed-fix
just federation-cli-smoke /tmp/cdk-fed-fix
just federation-cli-slow-member-smoke /tmp/cdk-fed-fix

# 2. Local regtest (Bitcoin + LN + Mints) / signet federation
# nix develop .#regtest
# just regtest
# scripts/run_local_signet_federation.sh

# 3. Core crate test commands (use 16 MiB test stack per maintainer guide)
export RUST_MIN_STACK=16777216
cargo test -p cdk-common --features federation,test
cargo test -p cdk --features "mint wallet federation" -- mint::federation
cargo test -p cdk --features "mint wallet federation" -- wallet::federation
cargo test -p cdk-federation --all-features
cargo test -p cdk-axum --features "federation federation-bdk federation-bark" -- federation::tests
cargo test -p cdk-bark
cargo test -p cdk-sqlite --features federation-bark
```

---

## Master Status Tracker

| ID | Part | Severity | Summary | Reproduced | Fixed | Verified | Commit |
|---|---|---|---|---|---|---|---|
| **P1-01** | Part 1 | Critical | Bark custody arbitrary-message threshold signing oracle | [x] | [x] | [x] | `ae8a286e5` |
| **P1-02** | Part 1 | Critical | Single member un-reserves `Reserved` UTXOs (double-spend) & freezes post-liability UTXOs | [x] | [x] | [x] | `d5f12cd1e` |
| **P1-03** | Part 1 | Critical | Unvalidated `change_output.derivation_index` strands change / collapsed-round race | [x] | [x] | [x] | `e5ee9e482` |
| **P1-04** | Part 1 | Critical | Wallet `FederatedMintConnector` `melt_change_outputs` cap leak + live finalization loses change | [x] | [x] | [x] | `25e9f6f21` |
| **P1-05** | Part 1 | Critical | Bark emergency exit escalation bypassed & operator failover bricked (`Refresh`/`Exit`) | [x] | [x] | [x] | `b88ca1892` |
| **P1-06** | Part 1 | Critical | `Mint` apply accepts reused blinded outputs on `Paid` quotes (accounting corruption / fund loss) | [x] | [x] | [x] | `5fdd7fddf` |
| **P1-07** | Part 1 | High | Mixed external + internal melt settlement on BOLT12/Custom freezes internally-settled funds | [x] | [x] | [x] | `a0abd9c38` |
| **P2-01** | Part 2 | Critical | Unauthenticated permanent federation-wide consensus halt via public `/v1/swap` or `/v1/mint` | [x] | [x] | [x] | `376831a2f` |
| **P2-02** | Part 2 | Critical | Multi-tx crash boundary in `apply_federation_melt` forks members on internal settlement | [x] | [x] | [x] | `c889b840c` |
| **P2-03** | Part 2 | Critical | Deterministic consensus fork & quote bricking after 16 sessions (`MAX(operation_index)` shadowing) | [x] | [x] | [x] | `820cd539a` |
| **P2-04** | Part 2 | Critical | State transfer consensus fork on internal melt-to-mint settlements (`e4ef165c9` interaction) | [x] | [x] | [x] | `9f66887bd` |
| **P2-05** | Part 2 | Critical | State transfer permanently bricked by Bark `EvidenceCertificate` rows | [x] | [x] | [x] | `9a7d4482a` |
| **P2-06** | Part 2 | Critical | State transfer permanently bricked by multi-deposit spent on-chain UTXO (`28b1c4a20` interaction) | [x] | [x] | [x] | `34fa679c8` |
| **P2-07** | Part 2 | Critical | `InMemoryFederationJournal::from_base_and_entries` rejects valid multi-key `ConsensusRejected` at base 0 | [x] | [x] | [x] | `cdda46494` |
| **P2-08** | Part 2 | Critical | Repeated `operation_id` across 16-session window skips unapplied entry & stalls `application_next_index` | [x] | [x] | [x] | `89cd5c78e` |
| **P2-09** | Part 2 | Critical | Permanent on-chain melt/settlement deadlock when `minimum_confirmations > 1` (and 1-block reorg) | [x] | [x] | [x] | `a3e4db12f` |
| **P2-10** | Part 2 | Critical | Bark `apply_failed_send_revocation` permanently fails after any signing retry, halting Bark & locking proofs | [x] | [x] | [x] | `564a5f58f` |
| **P3-01** | Part 3 | High | Single Byzantine member breaks wallet `post_restore`, `post_check_state`, `post_batch_check_mint_quote_status`, `get_melt_quote_status` | [x] | [x] | [x] | `1ac5a1be5` |
| **P3-02** | Part 3 | High | Recovery checkpoint `federation_materialized_state_floor` divergence & post-state-transfer premature pruning | [x] | [x] | [x] | `2f1db8b4e` |
| **P3-03** | Part 3 | High | AlephBFT local loopback conflates inbound `Full` backpressure with closed receiver, halting consensus | [x] | [x] | [x] | `0348087ae` |
| **P3-04** | Part 3 | High | RBF replacement mis-zips `fee_contributions` against BDK-shuffled `recipient_outputs` | [x] | [x] | [x] | `e12829c11` |
| **P3-05** | Part 3 | High | `select_payment_inputs` over-reservation fallback sweeps unsorted UTXOs at uncapped fee rate | [x] | [x] | [x] | `c19095cc0` |
| **P3-06** | Part 3 | High | `submit_federated_bark_melt_with_plan` drops Cashu rejection errors & breaks idempotent retries / VTXO races | [x] | [x] | [x] | `1acc67d6b` |
| **P3-07** | Part 3 | High | Bark `FederatedBarkRecoveryDriver::reconcile` advances `local_frontier` past unreplayed operations | [x] | [x] | [x] | `3e32181b5` |
| **P3-08** | Part 3 | High | Bark concurrent receive-quote locator collision bricks NUT-19 retries for 24h | [x] | [x] | [x] | `46d69e157` |
| **P3-09** | Part 3 | High | Bark outgoing `SendSucceeded` evidence-delivery wake double-shifts fallback collector round | [x] | [x] | [x] | `b15064a5e` |
| **P3-10** | Part 3 | Med-High | Non-blocking FROST Round 3 shares non-waiting `outbound_admission` semaphore & races `TransactionSigned` | [x] | [x] | [x] | `f0a411516` |
| **P3-11** | Part 3 | Med-High | Durable DKG sequence replay protection bypassed post-restart within 600s reorder window | [x] | [x] | [x] | `0a00acbe6` |

---

## Part 1 — Critical: Fund Loss & Custody Compromise

### P1-01 (Review #1): Arbitrary-Message Threshold Signing Oracle in Bark Custody
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/frost_signing.rs:2651-2843` (`validate_bark_authorization`)
  - `crates/cdk-federation-bark/src/operation.rs:1056-1091, 3308-3378, 3502-3529`
  - `crates/cdk-axum/src/federation/frost_signing_routes.rs:48-123`
  - `crates/cdk-axum/src/federation/bark_custody_routes.rs:21-133`
  - `crates/cdk-bark/src/custody.rs`
- **Root Cause:** `validate_bark_authorization` never re-derives or binds `typed.message` to the accepted Bark `ActionPlan`, VTXO spend, or `request_transcript`; `request_transcript` is only prefix-checked against public fields; `typed.reference.protocol` is unconstrained by `plan.kind`; `object_ordinal` is unbounded; HTTP signing routes do not enforce `verified.sender() == action.actor`; and `Refresh`/`EmergencyExit` do not enforce maintenance trigger quorum or `ExitRegistered` phase.
- **Reproduction Strategy:**
  - In a local multi-member `cdk-axum` Bark federation harness (`crates/cdk-axum/src/federation/tests/frost_signing.rs` or Bark custody route test), accept any `ActionPlan` reserving VTXO `V` at locator `L`.
  - Have a single member (even a non-actor member) send signed Round 1 / Round 2 requests with an arbitrary 32-byte `message` (e.g. `[0x42; 32]`), valid public `request_transcript` prefix, arbitrary `object_ordinal`, and `OrdinaryFrost` / `VirtualMusig2` protocol.
  - Confirm honest signers currently return valid signature shares that aggregate into a valid threshold signature over the arbitrary message.
- **Cleanest Fix:**
  - Introduce a deterministic Bark signing-request validator in `cdk-federation-bark` / `cdk-bark` / `cdk-federation` analogous to `validate_onchain_authorization`:
    1. Enforce `verified.sender() == active_actor` (from the current plan or latest `SigningAttemptAdvanced` transition) on Bark custody / FROST routes.
    2. Restrict `typed.reference.protocol` to the exact protocol(s) permitted by `plan.kind` and phase (e.g., disallow `ExitPlanned` signing before `ExitRegistered`; require trigger quorum for `Refresh`/`EmergencyExit`).
    3. Bind the exact signing payload/transcript inside the authorization request so every signer independently parses and validates the Bitcoin/Arkoor/round/HTLC transaction or mailbox commitment against the accepted `ActionPlan` (inputs, outputs, destination/payment_hash, amounts, fee, Ark server pubkey, tweak) and re-derives `expected_message`—rejecting unless `typed.message == expected_message` and `typed.request_transcript == expected_transcript` (exact equality, not `starts_with`).
    4. Bound `object_ordinal` to the exact input/cosign count authorized by the plan.
- **Verification:**
  - Reproduction test now rejects arbitrary `message`, trailing `request_transcript` bytes, wrong `protocol`, non-actor `sender`, out-of-range `object_ordinal`, and unquorumed maintenance signing.
  - Run `cargo test -p cdk-federation-bark`, `cargo test -p cdk-bark`, `cargo test -p cdk-federation --all-features`, `cargo test -p cdk-axum --features "federation federation-bdk federation-bark" -- frost_signing`.

---

### P1-02 (Review #2): Single Byzantine Member Un-Reserves `Reserved` UTXOs (Double-Spend) & Permanently Freezes Post-Liability UTXOs
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/chain_observation.rs:822-829, 862-871, 883-902, 947-970, 1016-1025, 1323-1327`
  - `crates/cdk/src/mint/federation/chain_observation.rs:37-131`
- **Root Cause:** Single conflicting deposit or mismatched-block reorg observation calls `quarantine(utxo, observer)` unconditionally, clobbering `Reserved -> Quarantined` (which `repair_quarantine` immediately turns into `Spendable` on `liability_issued == false` UTXOs, breaking sticky reservations and enabling Bark-recovery-vs-melt double-spend) and setting `Quarantined + liability_alarm = true` permanently on `liability_issued == true` UTXOs.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/chain_observation.rs` (and multi-member local deployment / `cdk-axum` test):
    1. Reach quorum on a deposit UTXO `U` (`liability_issued == false`), reserve it (`Reserved`) via a melt proposal or Bark recovery reservation, then submit 1 Byzantine member's deposit observation with a bogus `block_hash` / `value` -> observe `U.state` flip to `Spendable`.
    2. Reach quorum on a post-liability UTXO (`liability_issued == true`), submit 1 Byzantine member's bogus deposit/reorg observation -> observe `U.state == Quarantined` and `liability_alarm == true` permanently.
- **Cleanest Fix:**
  - Once a UTXO is `Reserved` or `Spent`, never allow deposit/reorg observations to change `utxo.state` out of `Reserved`/`Spent` (still record minority conflicting observers for diagnostics if useful, without calling `quarantine()`).
  - For `Spendable` UTXOs (especially post-liability), require conflicting evidence to reach threshold (or break the honest quorum) before transitioning to `Quarantined` or setting `liability_alarm`; a single dissenting member when `matching_confirmed_observers() >= required_observers` must only be recorded in `conflicting_observers` as a diagnostic without freezing the UTXO or latching `liability_alarm`.
- **Verification:**
  - Both reproduction tests confirm `Reserved` stays `Reserved` and post-liability `Spendable` stays `Spendable` with `liability_alarm == false` under a single Byzantine observation, while genuine quorum-level reorgs/conflicts still quarantine and alarm as specified.
  - Run `cargo test -p cdk-common --features federation,test -- chain_observation` and `cargo test -p cdk --features "mint wallet federation" -- chain_observation`.

---

### P1-03 (Review #3): Unvalidated `change_output.derivation_index` Strands Change Funds & Collapsed-Round Race
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/transaction_policy.rs:405-421`
  - `crates/cdk/src/mint/federation/transaction_state.rs:62-167, 170-245`
  - `crates/cdk-federation/src/wallet_liveness.rs:543-582, 740-758`
- **Root Cause:** `validate_onchain_transaction_proposal_lifecycle`, `apply_federation_transaction_proposal`, and `federation_transaction_signing_authorization` derive the change script directly from `change.derivation_index` without verifying that an accepted `FederationAddressAllocation` exists for `(Internal, "wallet-change-{batch_id}")` at that exact `derivation_index`.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/transaction_policy.rs` / `transaction_signing.rs` and `crates/cdk-axum/src/federation/tests/rbf.rs`:
    1. Submit a `TransactionProposal` with `change_output.derivation_index = 2_000_000_000` without any `AddressAllocation` -> confirm it is currently accepted and authorized for signing.
    2. Simulate two competing `[AddressAllocation(wallet-change-B1), TransactionProposal(B1, idx=0)]` and `[AddressAllocation(wallet-change-B2), TransactionProposal(B2, idx=0)]` -> confirm `B2`'s proposal is accepted with `idx=0` even though `B2` was allocated `idx=1`.
- **Cleanest Fix:**
  - Define the canonical change allocation key helper `federation_onchain_change_allocation_key(batch_id)` in `cdk-common` (shared by `wallet_liveness.rs`, `transaction_state.rs`, and `transaction_policy.rs`).
  - In `apply_federation_transaction_proposal` (inside the apply tx, via O(1) `load_federation_address_allocation_in_tx`) and in `federation_transaction_signing_authorization`, require that if `proposal.change_output` is `Some(change)`, the consensus allocation for `(scope, Internal, change_key)` exists and has `allocation.derivation_index == change.derivation_index` (for replacements, match the original lineage's `batch_id` allocation key).
  - In `wallet_liveness.rs`, if a collapsed `[AddressAllocation, TransactionProposal]` round loses an index race (`AddressAllocation` succeeds with `N+1` while `TransactionProposal` is rejected for mismatched index), the next round naturally reads the now-allocated `N+1` for `change_key` and submits only the proposal.
- **Verification:**
  - Both reproductions now reject unallocated and mismatched change derivation indices at both consensus apply and FROST signing authorization; collapsed happy-path single-round proposals still succeed when uncontested, and contested races cleanly retry with the allocated index.
  - Run `cargo test -p cdk --features "mint wallet federation" -- transaction` and `cargo test -p cdk-axum --features "federation federation-bdk" -- rbf`.

---

### P1-04 (Review #4): Silent Permanent Loss of Wallet Melt Change (`FederatedMintConnector`)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/wallet/federation.rs:260, 1818-1889, 2287-2292`
  - `crates/cdk/src/wallet/melt/mod.rs:196-204, 320-345`
  - `crates/cdk/src/wallet/melt/saga/mod.rs:113-231, 1082-1150`
- **Root Cause:** `melt_change_outputs` (1,024-entry cap, no eviction) leaks on every synchronous/failed/zero-change melt because `post_melt` never cleans it up and `aggregate_melt_quote_status_response` returns early before `.remove(quote_id)`. Once full (or on connector rebuild), `get_melt_quote_status` strips `change` to `None`, and live WS (`reconcile_melt_status`) / `execute_async` pass `change: None` straight into `finalize_melt_common`, silently burning change and deleting the saga.
- **Reproduction Strategy:**
  - In `crates/cdk/src/wallet/federation/tests.rs` (and local fake-wallet federation deployment with `cdk` wallet):
    1. Perform 1,025 melts (or recreate the `FederatedMintConnector` while an async melt is `Pending`), then let the melt transition to `Paid` with non-zero change and finalize via `reconcile_melt_status` / `get_melt_quote_status`.
    2. Observe `melt_change_outputs.len() == 1024`, `get_melt_quote_status` returning `change: None`, and `finalize_melt_common` deleting the saga with 0 change proofs saved to wallet DB.
- **Cleanest Fix:**
  - In `FederatedMintConnector`:
    1. Clean up `melt_change_outputs.remove(quote_id)` on terminal `post_melt` outcomes (`Paid`, `Failed`, `Unpaid`, definitive errors) and on terminal `get_melt_quote_status` outcomes even when `first_change` is `None` or empty.
    2. Replace plain `HashMap` cap-drop with bounded FIFO/LRU eviction (`VecDeque` / ordered map) so active pending melts are not dropped by stale entries.
  - In wallet melt finalization (`crates/cdk/src/wallet/melt/mod.rs` & `saga/mod.rs`):
    3. When finalizing a `Paid` melt that had persisted change `BlindedMessage`s (`change_outputs`) and `response.change()` is `None` while the paid amount + fee_paid leaves expected change (or on a federated connector where `confirm_paid_melt_notification()` is true), call the output-bound `/v1/restore` path using the saga's persisted `change_outputs` *before* calling `finalize_melt_common` and deleting the saga (or verify/pass persisted outputs so change is never silently dropped).
- **Verification:**
  - Both >1,024-melt and recreated-connector async/WS melt reproductions preserve 100% of change proofs.
  - Run `cargo test -p cdk --features "mint wallet federation" -- wallet::federation` and `just federation-cli-smoke /tmp/cdk-fed-fix`.

---

### P1-05 (Review #5): Bark Emergency Exit Escalation Bypassed & Operator Failover Bricked
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/maintenance.rs:308-324`
  - `crates/cdk-bark/src/custody.rs:793-810`
  - `crates/cdk/src/mint/federation/projection.rs:164-174, 243, 297, 324, 1338`
  - `crates/cdk-bark/src/runtime/maintenance.rs:681-686, 796-803`
- **Root Cause:** Four coupled `SigningAttemptAdvanced` / failover bugs:
  1. `maintenance.rs:308` checks `action.phase == RefreshPlanned` instead of `action.effective_phase() == RefreshPlanned`.
  2. `custody.rs:799` requires `transition.actor == plan.actor`, rejecting operator failover (`advance_actor_attempt`).
  3. `projection.rs:1338` checks `action.phase != ExitPlanned` instead of `effective_phase()`, and `runtime/maintenance.rs:684, 799-803` construct invalid `predecessor_operation_id`s after failover in `ExitPlanned`.
  4. `projection.rs:243, 297, 324` match `action.phase` instead of `action.effective_phase()`, rejecting `Succeeded` observations after failover in `ExitPublished`.
- **Reproduction Strategy:**
  - Add targeted tests in `crates/cdk-bark/src/tests.rs` and `crates/cdk/src/mint/federation/tests/` covering:
    1. `RefreshPlanned` → `SigningAttemptAdvanced` → chain height reaches `emergency_height` → confirm `execute_refresh` skips `propose_exit`.
    2. `RefreshPlanned` / `ExitRegistered` → `advance_actor_attempt(Member 2)` → confirm `validate_authorization_entry` rejects Member 2.
    3. `ExitPlanned` → `advance_actor_attempt(Member 2)` → `ExitRegistered` → `ExitPublished` → `advance_actor_attempt(Member 3)` → `MemberObservation(Succeeded)` → confirm current rejection at each step.
- **Cleanest Fix:**
  - Consistently use `action.effective_phase()` in `maintenance.rs:308`, `projection.rs:1338`, and `projection.rs:243, 297, 324`.
  - In `custody.rs:799`, allow `transition.actor` to be any roster member authorized by the accepted `SigningAttemptAdvanced` transition (matching consensus & `frost_signing.rs`) rather than forcing `transition.actor == plan.actor`.
  - In `runtime/maintenance.rs:684`, set `ExitRegistered.predecessor_operation_id = action.latest_operation_id`; in `runtime/maintenance.rs:799-803`, set `ExitPublished.predecessor_operation_id = action.latest_operation_id` (or compare `custody_attempt.entry.index > registered_entry.index`).
- **Verification:**
  - All three end-to-end failover & emergency-exit escalation tests pass.
  - Run `cargo test -p cdk-bark`, `cargo test -p cdk-federation-bark`, `cargo test -p cdk --features "mint wallet federation federation-bark"`.

---

### P1-06 (Review #6): `Mint` Apply Silently Accepts Reused Blinded Outputs on `Paid` Quotes
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/helpers.rs:402-430` (`validate_federation_mint_quote_states_for_signing`)
  - `crates/cdk/src/mint/federation/application.rs:2350-2473, 4059-4170`
- **Root Cause:** `validate_federation_mint_quote_states_for_signing` permits `MintQuoteState::Paid` even when `signatures_present == existing_signatures.len() > 0`. Apply signs the reused blinded secrets under the new quote's denomination, writes `federation_signature_shares`, skips `add_blinded_messages`/`add_blind_signatures`/`add_completed_operation`, and marks the quote `Issued`.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/mint.rs` (and local fake-wallet deployment): mint 1 sat with blinded output `B1`, pay a new 1,000-sat `MintQuote` `Q2`, and submit `Mint(Q2)` reusing `B1` with `amount = 1000`.
  - Observe `Q2` transitioning to `Issued`, 1,000-sat signature shares returned, and `keyset_amounts.total_issued` remaining at `1` instead of `1001`.
- **Cleanest Fix:**
  - In `validate_federation_mint_quote_states_for_signing`, if any quote is `MintQuoteState::Paid` and `signatures_present > 0`, return `Err(Error::BlindedMessageAlreadySigned)` (and note exact crash-recovery replay of an already-`Issued` quote continues to take the `MintQuoteState::Issued` branch where `signatures_present == expected_signature_count` AND existing signatures/shares belong to the same `operation_id`).
  - Also verify on the `MintQuoteState::Issued` replay branch that the existing signatures actually match this `entry.operation_id` (not a different quote's blinded outputs).
  - Coordinate with **P2-01** so `Error::BlindedMessageAlreadySigned` is a definitive rejection.
- **Verification:**
  - Reproduction test rejects `Mint(Q2)` deterministically with `BlindedMessageAlreadySigned`, leaving `Q2` `Paid`, `keyset_amounts` intact, and zero shares written for `Q2`.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::mint` and `parity`.

---

### P1-07 (Review #7): Mixed External Payment + Internal Melt Settlement Freezes Funds on BOLT12 / Custom Quotes
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:3478-3511` (`federation_mint_payment_evidence_covers_amount_with_history_start`)
  - `crates/cdk/src/mint/federation/application.rs:3887-3925` (`apply_mint_payment_observations_to_quote_with_history_start`)
  - `crates/cdk/src/mint/melt/shared.rs:1598-1745`
- **Root Cause:** `federation_mint_payment_evidence_covers_amount_with_history_start` only subtracts `internal` from `required_amount` when `quote.payment_method.is_onchain()`, assuming non-onchain payment observations already include internal settlements—which is false because external backends never observe internal melts.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/melt.rs`: create a reusable BOLT12 (or Custom) `MintQuote`, credit 100 sat via external payment observation quorum, then internally melt 50 sat to the same quote (`amount_paid == 150`), then submit `Mint` for 150 sat (or 100 sat then 50 sat).
  - Observe `Mint` failing with `Error::UnpaidQuote` even though the melter's 50 sat proofs are already `Spent`.
- **Cleanest Fix:**
  - Check how payment observers report `amount_paid` for BOLT12/Custom (`crates/cdk-federation/src/payment_observation.rs:1652`): external backends report only external payments they observed, NOT internal settlements.
  - Subtract `internal` consistently (or track external-vs-internal observation accounting cleanly across both `federation_mint_payment_evidence_covers_amount_with_history_start` and `apply_mint_payment_observations_to_quote_with_history_start`), ensuring an external payment observation never double-counts an internal settlement AND both sum cleanly toward `amount_paid` and mint issuance evidence.
- **Verification:**
  - Reproduction test mints all 150 sat (both single-mint 150 and split 100+50), while still rejecting over-issuance (>150) and rejecting external observation double-counting.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::melt`.

---

> ### ⏸️ COMPACT CHECKPOINT 1 (End of Part 1)
> Once **P1-01 through P1-07** are reproduced, fixed, verified locally, updated in this plan, and committed:
> **Stop and run `/compact` before beginning Part 2.**

---

## Part 2 — Critical: Consensus Halts, Deterministic Forks & Bricked Recovery / State Transfer

### P2-01 (Review #8): Unauthenticated Permanent Federation-Wide Consensus Halt via Public `/v1/swap` or `/v1/mint`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:2213-2255, 4244-4292, 2350-2361, 4059-4068`
  - `crates/cdk-sql-common/src/mint/proofs.rs:129-188, 367-420`
  - `crates/cdk/src/mint/federation/mod.rs:41-47` (`is_definitive_federation_apply_rejection`)
- **Root Cause:** Mixed spent+fresh or spent+pending inputs in `Swap` cause `tx.get_proofs(&input_ys)` to return `Database(ProofNotFound)` / `Database(Internal)`; reused outputs in `Swap` return `Error::BlindedMessageAlreadySigned`; partially reused outputs in `Swap`/`Mint` return `Error::Custom(...)`. None of these match `is_definitive_federation_apply_rejection`, so every honest member marks the journal entry `Failed` and permanently halts AlephBFT (surviving restarts).
- **Reproduction Strategy:**
  - Run against BOTH a live multi-member local deployment (`just federation-test-configs /tmp/cdk-fed-fix` + `POST /v1/swap`) AND `crates/cdk-axum/src/federation/tests/aleph_value_flow.rs`:
    1. Submit `POST /v1/swap` with `[P_spent, P_fresh]`.
    2. Submit `POST /v1/swap` with `[P_fresh] -> [B_already_signed]`.
    3. Submit `POST /v1/swap` with `[P_fresh] -> [B_already_signed, B_fresh]`.
    4. Submit `POST /v1/mint` with `[B_already_signed, B_fresh]`.
  - Confirm all 4 members halt consensus before the fix.
- **Cleanest Fix:**
  - In `Swap` apply (both batch and single-op paths): when `tx.add_proofs` returns `Duplicate | AttemptUpdateSpentProof`, call `tx.get_proofs_states(&input_ys)` (which handles missing/mixed rows without throwing `ProofNotFound`/`Internal`) and classify deterministically:
    - If ALL inputs are `Some(State::Spent)` AND all `existing_signatures` are present → existing idempotent replay check (single-op fallback verifies operation ownership).
    - If ANY input is `Some(State::Spent)` → return `Err(Error::TokenAlreadySpent)`.
    - If ANY input is `Some(State::Pending | State::Reserved | State::PendingSpent)` → return `Err(Error::TokenPending)`.
  - For partially reused blinded outputs on fresh inputs (Swap and Mint), return `Err(Error::BlindedMessageAlreadySigned)` instead of `Error::Custom(...)`.
  - Add `Error::BlindedMessageAlreadySigned` to `is_definitive_federation_apply_rejection` (`crates/cdk/src/mint/federation/mod.rs:41-47`).
- **Verification:**
  - Re-run all 4 cases against local multi-member deployment and `cdk-axum` live session: every request returns a deterministic Cashu rejection, journal records `Rejected`, and consensus continues processing subsequent swaps/mints cleanly (including across restarts).
  - Run `cargo test -p cdk --features "mint wallet federation" -- swap` and `cargo test -p cdk-axum --features federation -- aleph_value_flow`.

---

### P2-02 (Review #9): Multi-Transaction Crash Boundary in `apply_federation_melt` Forks Members on Internal Settlement
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/melt/mod.rs:1416-1560` (`melt_federation`)
  - `crates/cdk/src/mint/federation/application.rs:4742-4788` (`apply_federation_melt`)
  - `crates/cdk/src/mint/melt/shared.rs:1550-1765` (`finalize_federation_internal_melt_quote`)
- **Root Cause:** `apply_federation_melt` splits work across 3 DB transactions (Tx 1 `setup_melt` → Tx 2 `finalize_federation_internal_melt_quote` → Tx 3 `persist_pending_onchain_intent` + journal `Applied`). Crashing between Tx 1 and Tx 2 (or before `compensate_all` on internal-settlement error) causes restart replay to hit `if quote.state == MeltQuoteState::Pending { return Ok(...); }`, skipping internal settlement/compensation, marking the entry `Applied` in `Pending` state, and permanently forking from peers.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/melt.rs`: inject a test failure (or simulate crash state after `setup_melt` commits while journal entry is still `Accepted`) for (a) a valid internal melt and (b) an internal melt targeting an already-paid Bolt11 mint quote (`RequestAlreadyPaid`). Replay `apply_accepted_federation_operation` and compare DB state + `materialized_state_digest` against a non-crashing peer.
  - Confirm member A ends `Applied` + `Pending` while member B ends `Applied` + `Paid` (case a) or `Rejected(RequestAlreadyPaid)` (case b).
- **Cleanest Fix:**
  - Unify federated melt application into a **single database transaction** (`setup_melt_in_tx` + conditional internal settlement in tx OR `persist_pending_onchain_intent` in tx + `record_federation_operation_application_state` in the exact same tx, publishing PubSub notifications only after commit)—restoring the documented `One apply transaction per operation` invariant (`docs/federation/storage-and-retention.md:45`) cleanly with zero crash window and zero need for post-hoc compensation.
- **Verification:**
  - Crash-injection tests at every boundary (before commit / after commit) converge identically with non-crashing peers in journal status, quote/proof state, and `materialized_state_digest`.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::melt` and `parity`.

---

### P2-03 (Review #10): Deterministic Consensus Fork & Permanent Quote Bricking After 16 Sessions (`MAX(operation_index)` Conflict-Key Shadowing)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:3177-3216, 3225-3281, 3402-3448`
  - `crates/cdk-sql-common/src/mint/federation/journal.rs:1930-1946, 3057-3068`
- **Root Cause:** `get_federation_journal_entry(ConflictKey(k), None)` selects `MAX(operation_index)`. After 16 sessions, an apply-`Rejected` mismatched `MintQuote`/`MeltQuote`/`Melt` inserts a higher-indexed row into `federation_journal_conflict_keys` that shadows the original `Applied` row. Uncompacted members (`history_start == None`) reject later operations with `UnknownQuote`; compacted/state-transferred members (`history_start.is_some()`) fall back to `get_mint_quote`/`get_melt_quote` and apply them—causing a deterministic fork.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/replay_window.rs`: apply `MintQuote(Q)` in session 0, advance to session 17, accept+apply-reject a mismatched `MintQuote(Q)` at `i2`, then apply `MintQuotePayment(Q)` / `Mint(Q)` at `i3` on two mints (one with no retention floor, one with `retention_floor = Some(0)` or state-transfer base).
  - Confirm full-history mint rejects with `UnknownQuote` while compacted mint applies `i3`. Repeat for `MeltQuote` + `Melt` and `federation_melt_applied_before`.
- **Cleanest Fix:**
  - Either add a targeted query / filter for `has_applied_federation_journal_entry_for_conflict_key_before(conflict_key, before_index)` (checking `EXISTS (SELECT 1 FROM federation_journal_conflict_keys k JOIN federation_journal_entries e ON e.operation_index = k.operation_index WHERE k.conflict_key = :key AND k.operation_index < :before AND e.status = 'applied')`) OR loop backwards via `before = Some(entry.index)` (as `federation_melt_applied_before` partially does, and fix lines 3436-3442 there so it checks for any `Applied` row >= `before_operation_index`, not `MAX`). The `EXISTS` indexed query in SQL is O(1) and completely eliminates `MAX` shadowing in both `require_prior_applied_quote_operation*` and `federation_melt_applied_before*`.
- **Verification:**
  - Reproduction test proves full-history, compacted, and state-transferred members produce identical outcomes on post-window mismatched quote/melt replays.
  - Run `cargo test -p cdk --features "mint wallet federation" -- replay_window` and `cargo test -p cdk-sqlite --features federation-bark`.

---

### P2-04 (Review #11): State Transfer Consensus Fork on Internal Melt-to-Mint Settlements
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/state_transfer.rs:521-546`
  - `crates/cdk/src/mint/federation/state_install.rs:273-310, 664-715`
  - `crates/cdk/src/mint/federation/application.rs:3355-3398, 3887-3917`
- **Root Cause:** `state_transfer.rs` omits `quote.payments`, and `state_install.rs:690-694` writes synthetic `"federation:state-transfer:{quote}"` payment IDs, causing `federation_internal_settlement_amount_before` to evaluate to `0` on state-transferred members vs `amount` on genesis-replayed peers.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/state_transfer.rs`: settle a mint quote `Q` via internal melt `M`, capture scheduled checkpoint `S`, install state transfer on member 4 at `S`, then submit `Mint(Q)` (and in a second case, submit a subsequent on-chain deposit to an internally settled on-chain mint quote).
  - Confirm member 4 diverges (`Rejected(UnpaidQuote)` vs `Applied` on members 1-3).
- **Cleanest Fix:**
  - Include canonical internal-settlement payment entries (sorted `(payment_id, amount)` for payments referencing a paid `MeltQuote`, or canonical sorted `payments` fields with consensus-deterministic `(payment_id, amount)` excluding wall-clock timestamp) in `mint_quote_row` (`state_transfer.rs`), install `melt_quotes` before `mint_quotes` in `state_install.rs`, and reconstruct those exact payment records during install so `quote.payments` and `federation_internal_settlement_amount_before` are identical across genesis and state-transferred members.
  - Update golden state-transfer vectors if cut-through format changes (`docs/federation.md`).
- **Verification:**
  - Reproduction test proves member 4 applies `Mint(Q)` and subsequent on-chain deposits identically to members 1-3 and produces identical `application_digest` and `materialized_state_digest`.
  - Run `cargo test -p cdk-axum --features "federation federation-bdk" -- state_transfer` and `cargo test -p cdk --features "mint wallet federation" -- state_transfer`.

---

### P2-05 (Review #12a): State Transfer Permanently Bricked by Bark `EvidenceCertificate` Rows
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-sql-common/src/mint/federation/bark_projection.rs:1137-1169, 1234-1242, 1374-1406`
- **Root Cause:** `apply_bark_operation` writes `FederationBarkOperation::EvidenceCertificate` records into `federation_bark_observations`, but `install_bark_projection_rows` unconditionally rejects any observation row whose `operation` is not `FederationBarkOperation::MemberObservation`.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/state_transfer.rs` (with `federation-bark`) or `cdk-sqlite` storage conformance test: apply a Bark incoming receive `EvidenceCertificate`, capture scheduled checkpoint snapshot, and run `install_federation_state_transfer` on an empty member.
  - Confirm it fails with `OperationStateInvalid("Bark observation row does not hold a member observation")`.
- **Cleanest Fix:**
  - Share the observation insertion helper between `apply_observation` and `install_bark_projection_rows` so `install_bark_projection_rows` handles both `FederationBarkOperation::MemberObservation` and `FederationBarkOperation::EvidenceCertificate` with the exact same column bindings (`action_id`, `observer_member_id`, `observation_epoch`, `record_json`) as `apply_observation`.
- **Verification:**
  - State transfer with live Bark `EvidenceCertificate` rows installs cleanly and passes `materialized_state_digest` equality and post-install Bark operations.
  - Run `cargo test -p cdk-sqlite --features federation-bark` and `cargo test -p cdk-axum --features "federation federation-bark" -- state_transfer`.

---

### P2-06 (Review #12b): State Transfer Permanently Bricked by Multi-Deposit Spent On-Chain UTXO
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/chain_observation.rs:372-378, 684-713, 1368-1381`
  - `crates/cdk/src/mint/federation/state_install.rs:664-685`
- **Root Cause:** `FederationSpentWalletUtxo` drops confirmation `operation_index` (and `28b1c4a20` eagerly maps all `Spent` rows to tombstones in `decode_loaded_outpoint`), so `quote_payment_at_or_before(quote, max_operation_index)` sums future spent deposits when replaying an earlier observation (`Obs1` at idx 13 sees `U1 + U2_spent` instead of `U1`), aborting `install_federation_state_transfer` on every future checkpoint.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/state_transfer.rs` (with `federation-bdk`) or `crates/cdk/src/mint/federation/tests/`: credit on-chain mint quote `Q` with Deposit 1 (`U1`, 50k sat) + `Obs1` quorum, then Deposit 2 (`U2`, 30k sat) + `Obs2` quorum, then spend `U2` in an outgoing melt, capture a scheduled checkpoint, and run `install_federation_state_transfer`.
  - Confirm install fails with `ChainObservationStateInvalid`.
- **Cleanest Fix:**
  - Store `confirmed_operation_index: u64` (the operation index at which the UTXO became spendable) inside `FederationSpentWalletUtxo` / `FederationSpentQuotePayment` (cut-through format update) AND filter spent tombstones in `quote_payment_at_or_before` by `payment.confirmed_operation_index <= max_operation_index` (matching `utxo_is_spendable_at_or_before` on live UTXOs).
- **Verification:**
  - Reproduction test installs state transfer cleanly both before and after retention pruning of `U2`, and verifies `materialized_state_digest` equality and subsequent deposits to `Q`.
  - Run `cargo test -p cdk-common --features federation,test -- chain_observation`, `cargo test -p cdk --features "mint wallet federation" -- state_transfer`, and `cargo test -p cdk-axum --features "federation federation-bdk" -- state_transfer`.

---

### P2-07 (Review #13): `InMemoryFederationJournal::from_base_and_entries` Rejects Valid Multi-Key `ConsensusRejected` Entries at `base_next_index == 0`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/journal.rs:981-1002` vs `1194-1204`
- **Root Cause:** Live finalization marks a multi-key operation (`TransactionProposal`, Bark `Application`) `ConsensusRejected` if **any** conflict key is held, whereas `from_base_and_entries` at `base_next_index == 0` fails if **any** conflict key lacks a holder (`existing_operation_id: "none"`).
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/journal.rs` tests and `crates/cdk-axum/src/federation/tests/aleph_restart.rs`: finalize two conflicting multi-key operations (`TransactionProposal` or `Application` sharing 1 key out of 2+) from index 0, so the second is `ConsensusRejected`, then restart a member (calling `reconstruct_from_retained_state`) and attempt genesis catch-up.
  - Confirm restart and catch-up fail with `ConflictingOperation { existing_operation_id: "none" }`.
- **Cleanest Fix:**
  - In `from_base_and_entries` (`journal.rs:981-1002`), when `!application_reserves_conflict_keys(&entry.application)` and `journal.base_next_index == 0`, require that **at least one** key in `conflict_keys` has `guarding_conflict_key_holder(k, entry_session).is_some()` (rather than requiring every key to have a holder).
- **Verification:**
  - Member restart, genesis catch-up, and index-0 state transfer succeed with multi-key `ConsensusRejected` entries, while invalid `ConsensusRejected` entries with zero held conflict keys are still rejected.
  - Run `cargo test -p cdk-common --features federation,test -- journal` and `cargo test -p cdk-axum --features federation -- aleph_restart`.

---

### P2-08 (Review #14): Repeated `operation_id` Across 16-Session Window Skips Unapplied Entry & Stalls `application_next_index`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-sql-common/src/mint/federation/journal.rs:3512-3565` (`get_federation_journal_application_states`)
  - `crates/cdk/src/mint/federation/application.rs:1561-1623, 2659-2681`
  - `crates/cdk-federation/src/operation_pipeline.rs:1740-1826`
- **Root Cause:** `get_federation_journal_application_states` maps rows by `operation_id` (overwriting earlier `(i1, Accepted)` with later `(i2, ConsensusRejected)`), and `apply_federation_journal_entries_batch`, `apply_accepted_federation_operation_inner`, `sync_persisted_application_states_for_entries`, and `verify_catch_up_rejections` key by `operation_id` instead of `operation_index`.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/catch_up.rs` (and `crates/cdk/src/mint/federation/tests/replay_window.rs`): order `OpX` at `i1` (`Accepted`) in session 0 and re-order `OpX` at `i2` (`ConsensusRejected`) in session 17; deliver both in one catch-up page to a lagging member.
  - Confirm `i1` is skipped, remains `Accepted` in SQL, and `application_next_index` stalls at `i1`.
- **Cleanest Fix:**
  - Key persisted application-state batch lookups by `operation_index` (`get_federation_journal_application_states_by_indices(&[u64]) -> BTreeMap<u64, FederationApplicationState>`), look up `FederationJournalEntryKey::Index(entry.index)` in `apply_accepted_federation_operation_inner`, and reconcile/verify catch-up rejections by `entry.index`.
- **Verification:**
  - Catch-up across repeated `operation_id` applies `i1`, skips `i2` as `ConsensusRejected`, advances `application_next_index` past `i2`, and promotes the target checkpoint.
  - Run `cargo test -p cdk --features "mint wallet federation" -- replay_window`, `cargo test -p cdk-sqlite --features federation-bark`, and `cargo test -p cdk-axum --features federation -- catch_up`.

---

### P2-09 (Review #15): Permanent On-Chain Melt/Settlement Deadlock When `minimum_confirmations > 1` (and 1-Block Reorg)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/broadcast.rs:171-181, 199-220`
  - `crates/cdk-bitcoin-wallet/src/federation.rs:596-614`
  - `crates/cdk-common/src/federation/transaction_proposal.rs:2689-2719`
- **Root Cause:** `broadcast.rs` submits `Confirmed { confirmation_depth: 1 }` as soon as 1 confirmation appears (which consensus ignores when `minimum_confirmations >= 2`), and then line 172 permanently skips the transaction for any observer that already recorded *any* `Confirmed { .. }` observation regardless of depth or `block_hash`.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/rbf.rs` (or `cdk-federation` broadcast unit test + local regtest/signet deployment with `minimum_confirmations = 2`):
    1. Mine 1 block containing a broadcast melt tx, run broadcaster round (submits depth=1 `Confirmed`), mine a 2nd block, run broadcaster round again -> observe broadcaster skips tx forever and melt never confirms.
    2. With `minimum_confirmations = 1`, confirm in orphan block `B1`, reorg into canonical block `B2` -> observe broadcaster never submits `Confirmed { block_hash: B2 }`.
- **Cleanest Fix:**
  - In `broadcast.rs`:
    1. Only submit `FederationTransactionBroadcastResult::Confirmed` when `confirmation.confirmation_depth >= broadcast.settlement_policy.minimum_confirmations` (avoiding noisy sub-threshold observations entirely).
    2. Replace the skip guard at lines 171-181 so it only skips when the observer already recorded a `Confirmed` observation matching the current `(confirmation.block_hash, confirmation.block_height)` with `confirmation_depth >= broadcast.settlement_policy.minimum_confirmations` (and re-submits if a reorg changed `block_hash`/`block_height` or a previously recorded observation had insufficient depth).
- **Verification:**
  - Both `minimum_confirmations = 2` and 1-block reorg reproductions now reach `Confirmed` and finalize the melt quote cleanly.
  - Run `cargo test -p cdk-federation --all-features -- broadcast` and `cargo test -p cdk-axum --features "federation federation-bdk" -- rbf`.

---

### P2-10 (Review #16): Bark `apply_failed_send_revocation` Permanently Fails After Any Signing Retry
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/runtime/outgoing.rs:800-825` (line 822)
  - `crates/cdk-bark/src/runtime.rs:1666-1683`
  - `crates/cdk-bark/src/recovery_driver.rs:301-336`
- **Root Cause:** `revocation_completed_transition` sets `predecessor_operation_id = retry_op_id` after `SigningAttemptAdvanced`, which consensus accepts, but `apply_failed_send_revocation` rejects unless `completed.predecessor_operation_id == revocation_plan_entry.operation_id`, degrading every member to `RecoveryRequired` and locking melt proofs.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs`: run a failed-send revocation where attempt 1 fails with `CustodySignerUnavailable` (`SigningAttemptAdvanced`), attempt 2 succeeds (`RevocationCompleted`), then run `reconcile` / `apply_failed_send_revocation`.
  - Confirm `Err(Error::SendReconciliationFailed)` and runtime degradation.
- **Cleanest Fix:**
  - In `apply_failed_send_revocation`, validate `completed.predecessor_operation_id` against the revocation plan OR any accepted `SigningAttemptAdvanced` transition for `revocation_plan_entry.operation_id` (matching consensus `projection.rs:1250-1251`), rather than hardcoding equality with `revocation_plan_entry.operation_id`.
- **Verification:**
  - Reproduction test completes revocation cleanly across all members, emits `Failed` melt observation, and releases melt proofs.
  - Run `cargo test -p cdk-bark`.

---

> ### ⏸️ COMPACT CHECKPOINT 2 (End of Part 2)
> Once **P2-01 through P2-10** are reproduced, fixed, verified locally, updated in this plan, and committed:
> **Stop and run `/compact` before beginning Part 3.**

---

## Part 3 — High: BFT Safety/Liveness Regressions, Fee Corruption & Transport/Recovery Bugs

### P3-01 (Review #17): Single Byzantine Member Breaks Wallet `post_restore`, `post_check_state`, `post_batch_check_mint_quote_status`, and `get_melt_quote_status`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/wallet/federation.rs:1239-1270, 1305-1334, 1762-1791, 1928-1968, 2588-2611`
- **Root Cause:** `group_by_view` aborts on the first invalid member response via `?` instead of filtering invalid responses out; `collect_melt_quote_status_responses` stops before verifying BLS change shares; `collect_batch_mint_quote_status_responses` stops at `responses.len() >= threshold` without checking view agreement.
- **Reproduction Strategy:**
  - In `crates/cdk/src/wallet/federation/tests.rs` (4-member, threshold-3 federation): inject 1 fast Byzantine member returning (a) malformed restore response, (b) malformed check-state response, (c) wrong-length/mismatched batch mint quote status, and (d) matching `Paid` melt status with invalid BLS change share `c`.
  - Confirm all 4 wallet operations fail despite 3 honest members answering validly.
- **Cleanest Fix:**
  - Make `group_by_view` skip/log members whose `view_of` returns `Err` (or add `group_valid_by_view`) so malformed responses from `<= n - threshold` Byzantine members cannot poison an honest quorum.
  - In `collect_melt_quote_status_responses`, verify BLS change shares against retained outputs inside `stop_after` (matching `collect_melt_responses`).
  - In `collect_batch_mint_quote_status_responses`, require a threshold of valid matching views inside `stop_after` before terminating fanout.
- **Verification:**
  - All 4 adversarial Byzantine tests succeed cleanly with 3/4 honest members.
  - Run `cargo test -p cdk --features "mint wallet federation" -- wallet::federation`.

---

### P3-02 (Review #18): Recovery Checkpoint Materialized-State Floor Divergence & Post-State-Transfer Premature Pruning
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-sql-common/src/mint/federation/journal.rs:1369-1417, 2640-2660`
  - `crates/cdk-federation/src/checkpoint_manager.rs:828-864, 988-1003`
  - `crates/cdk-federation/src/retention.rs:59-76`
- **Root Cause:** (1) `federation_materialized_state_floor` reads un-quorumed scheduled candidates from `federation_checkpoints` without joining `federation_checkpoint_quorums` or consulting `checkpoint.scheduled_anchor_id`. (2) `install_federation_state_transfer_frontier` sets `retention_floor.journal_start = bounds.journal_start`, which can exceed the installed checkpoint's materialized-state floor and allow premature pruning of rows covered by the checkpoint's digest.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/recovery_barrier.rs` and `retention.rs`:
    1. Persist un-quorumed scheduled candidate `S2` on M1–M3, finalize recovery barrier `R` anchored to `S1`, catch up lagging M4 from `S1` to `R`, and run `audit_trusted_checkpoint_materialized_state` on M4 -> observe `MaterializedStateAuditMismatch`.
    2. Install state transfer at `S3` where `S2.journal_next_index < bounds.journal_start` with terminal entities in `[S2, bounds.journal_start)`, trigger `prune_history_below_retention_floor`, and run audit at `S3` -> observe `MaterializedStateAuditMismatch`.
- **Cleanest Fix:**
  - For `Recovery` checkpoints, resolve `previous` strictly from `checkpoint.scheduled_anchor_id` (returning `0` if `None`), never scanning un-quorumed candidates. For `Scheduled` checkpoints, only select the prior scheduled checkpoint with `scheduled_checkpoint_sequence == checkpoint.scheduled_checkpoint_sequence - 1` (or join `federation_checkpoint_quorums` / lineage).
  - Never allow `prune_federation_terminal_state` to prune above the trusted checkpoint's materialized-state floor (store/cap `terminal_prune_floor` at `min(retention_floor, trusted_checkpoint_materialized_floor)`).
- **Verification:**
  - Both recovery-checkpoint audit and post-state-transfer prune+audit reproductions pass with zero mismatch latch.
  - Run `cargo test -p cdk-axum --features federation -- "recovery_barrier|retention|state_transfer"`.

---

### P3-03 (Review #19): AlephBFT Local Loopback Conflates Inbound `Full` Backpressure with Closed Receiver
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/aleph_bft_network.rs:692-704, 1407-1418`
  - `crates/cdk-federation/src/aleph_bft_runtime.rs:214-223`
- **Root Cause:** `queue_local_aleph_bft_network_delivery` uses `try_send` and maps `TrySendError::Full` to `"AlephBFT local network receiver is closed"`, terminating the network pump and permanently halting consensus.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/aleph_network.rs` or `cdk-federation` unit test: fill `handle.incoming` to capacity (`4096`) and trigger `queue_local_aleph_bft_network_delivery` -> observe fatal `RuntimeUnavailable` / session halt.
- **Cleanest Fix:**
  - Add an async `send_incoming(&self, message: Vec<u8>)` method on `CdkAlephBftNetworkHandle` (or match `TrySendError::Full(msg)` and await `self.incoming.send(msg)` raced with shutdown cancellation), only returning a fatal closed error on `SendError`/`TrySendError::Closed`.
- **Verification:**
  - Saturated inbound channel applies backpressure and drains cleanly without halting AlephBFT; true receiver closure still terminates cleanly.
  - Run `cargo test -p cdk-federation --all-features -- aleph_bft` and `cargo test -p cdk-axum --features federation -- aleph_network`.

---

### P3-04 (Review #20): RBF Replacement Mis-Zips `fee_contributions` Against BDK-Shuffled `recipient_outputs`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/wallet_liveness.rs:926-930, 1119-1139`
  - `crates/cdk-common/src/federation/transaction_proposal.rs:957-958`
- **Root Cause:** `recipient_outputs` is sorted by BDK `output_index`, whereas `fee_contributions(&batch, fee_sat)` is ordered by `batch.intents`. Positional `zip` assigns fees to the wrong intents, breaking RBF or mischarging user reserves.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/rbf.rs`: construct a 2-intent batch with asymmetric `maximum_fee_sat` where `recipient_outputs` is reversed relative to `batch.intents` (`output_index` swapped), then trigger `propose_replacement` -> observe policy rejection (`fee_contribution_sat > maximum_fee_sat`) or misattributed fee.
- **Cleanest Fix:**
  - Build `BTreeMap<FederationOnchainPaymentIntentId, u64>` from `batch.intent_ids.iter().copied().zip(contributions)` and look up each `recipient.intent_id` when updating `recipient.fee_contribution_sat`.
- **Verification:**
  - Multi-intent RBF with shuffled outputs succeeds and charges each intent accurately.
  - Run `cargo test -p cdk-axum --features "federation federation-bdk" -- rbf`.

---

### P3-05 (Review #21): `select_payment_inputs` Over-Reservation Fallback Sweeps Unsorted UTXOs at Uncapped Fee Rate
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/transaction_policy.rs:174-211`
  - `crates/cdk-federation/src/wallet_liveness.rs:1074-1117`
- **Root Cause:** `select_payment_inputs` demands `recipients_sat + maximum_fee_sat + change_dust_sat` up front; when wallet balance is below that conservative sum (even though actual fee + change fits easily), `payment_inputs` falls back to sweeping up to 64 `OutPoint`-ordered UTXOs at the uncapped fee rate, failing `fee_contributions`.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/transaction_policy.rs` and `wallet_liveness.rs`: set up 1×100k sat + 9×1k sat UTXOs at `50 sat/vB` for an 80k sat melt (`maximum_fee_sat = 32_900`) -> confirm `select_payment_inputs` returns `None` and `payment_inputs` produces an invalid sweep exceeding `maximum_fee_sat`.
- **Cleanest Fix:**
  - Add tiered largest-first, rate-capped passes inside `select_payment_inputs`:
    1. Tier 1 (ideal): covers `recipients_sat + max(maximum_fee_sat, vbytes * rate) + change_dust_sat` (preserves full RBF headroom).
    2. Tier 2: covers `recipients_sat + vbytes * rate + change_dust_sat` (funded with non-dust change at capped rate).
    3. Tier 3: covers `recipients_sat + vbytes * rate` (exact/no-change spend at capped rate).
  - Never fall back to unsorted all-UTXO sweep at an uncapped rate.
- **Verification:**
  - Reproduction selects only the single 100k UTXO at valid capped fee rate and succeeds; full-headroom cases retain Tier 1 behavior.
  - Run `cargo test -p cdk --features "mint wallet federation" -- transaction_policy` and `cargo test -p cdk-federation --all-features -- wallet_liveness`.

---

### P3-06 (Review #22): `submit_federated_bark_melt_with_plan` Drops Cashu Rejection Errors & Breaks Retries / VTXO Races
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/node/outgoing.rs:911-981`
  - `crates/cdk-federation/src/operation_pipeline.rs:695-708`
- **Root Cause:** Non-primary members call `response.ensure_accepted()?` instead of `validate_federation_submit_response`, losing Cashu error codes; rank-0 publisher does not check if `melt_operation_id` already exists in the journal before submitting `[melt_envelope, plan_envelope]`, and fails HTTP if `plan_envelope` loses a VTXO race despite `melt_envelope` applying.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs` / `cdk-axum` Bark tests: (a) submit a rejected Bark melt (e.g., spent proofs) and inspect non-primary error codes; (b) retry an already-accepted `POST /v1/melt/bolt11` on rank-0; (c) race two concurrent melts competing for the same VTXO on rank-0.
- **Cleanest Fix:**
  - Use `validate_federation_submit_response` (extracting consensus Cashu rejection errors) on both non-primary and rank-0 `melt_response`.
  - On rank-0, check for an existing journal entry for `melt_operation_id` before building/submitting a new plan; if `melt_response` is `Applied` while `plan_response` is rejected (e.g. VTXO contention), log and return `Ok(melt_response)` since the melt is durably accepted and the background observer will plan it on the next cycle.
- **Verification:**
  - All 3 cases (rejection agreement, idempotent retry, concurrent VTXO race) succeed cleanly across threshold members.
  - Run `cargo test -p cdk-bark` and `cargo test -p cdk-axum --features "federation federation-bark"`.

---

### P3-07 (Review #23a): Bark `FederatedBarkRecoveryDriver::reconcile` Advances `local_frontier` Past Unreplayed Operations
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/recovery_driver.rs:97-250` (lines 106-109, 243-245)
  - `crates/cdk-bark/src/node/projection.rs:32-59`
- **Root Cause:** `reconcile` replays entries fetched at `T1`, then calls `record_projection_frontier(live_frontier)` fetched at `T2`, skipping any Bark operation applied between `T1` and `T2`.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs`: use a mock/barrier `FederatedBarkReplaySource` that commits a new Bark operation `N` between `entries` load and `replay_projection()` call -> confirm `local_frontier` jumps to `N` without replaying `N`.
- **Cleanest Fix:**
  - Record only the maximum `operation_index` actually covered by the replayed snapshot (`replayed_frontier`, bounded by the snapshot read at `T1` rather than re-querying a newer live frontier at `T2`).
- **Verification:**
  - Deterministic barrier test confirms `local_frontier` stays `< N` until `N` is actually replayed.
  - Run `cargo test -p cdk-bark`.

---

### P3-08 (Review #23b): Bark Concurrent Receive-Quote Locator Collision Bricks NUT-19 Retries for 24h
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/node/incoming.rs:1118-1193, 1431-1446`
  - `crates/cdk-bark/src/secret_store.rs:449-480, 706-715`
- **Root Cause:** Two members concurrently proposing `ReceiveIntent` pick the same `next_locator_index = K`; the losing quote keeps `Locator(K)` pinned in `secret_store`, causing every NUT-19 retry to resubmit the rejected intent for 24 hours.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs`: simulate two members picking `Locator(K)` for two quotes `Q1` and `Q2`, accepting `Q1` and rejecting `Q2`, then retrying `Q2` -> confirm retry keeps reusing `Locator(K)` and failing.
- **Cleanest Fix:**
  - When a `ReceiveIntent` is rejected specifically because its `destination` locator is already allocated to a different action (and `action_id` is NOT accepted in consensus), allow re-binding with a fresh `next_locator_index` (rotating the unaccepted receive secret binding locally and across peers, or checking `projection` for an unaccepted conflicted locator in `resumable.binding`).
- **Verification:**
  - Reproduction test shows `Q2` retry transparently allocates `Locator(K+1)` and succeeds.
  - Run `cargo test -p cdk-bark`.

---

### P3-09 (Review #23c): Bark Outgoing `SendSucceeded` Evidence-Delivery Wake Double-Shifts Fallback Collector Round
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/node/outgoing.rs:542-558, 900-906`
  - `crates/cdk-axum/src/federation/bark_secret_routes.rs:113-119, 169-176`
- **Root Cause:** `advance_federated_bark_melt_quote_from_evidence_delivery` passes `collector_fallback_round` as `observer_fallback_round`, causing line 542 to apply `scheduled_bark_evidence_collector_round` a second time and misroute attestations away from the active standby collector.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs` (3-of-5 federation): take primary actor offline after `SendHtlcsCosigned`, deliver a quorum of `SendSucceeded` attestations to standby collector Member 4 (`collector_fallback_round = 3`) -> confirm Member 4 skips assembling `EvidenceCertificate` and forwards to Member 5.
- **Cleanest Fix:**
  - Match the incoming path (`node/incoming.rs:282-300, 831-833`): pass `collector_fallback_round_override: Option<usize>` instead of feeding `collector_fallback_round` into `observer_fallback_round`.
- **Verification:**
  - Standby collector Member 4 immediately assembles and submits `EvidenceCertificate` upon receiving quorum attestations.
  - Run `cargo test -p cdk-bark` and `cargo test -p cdk-axum --features "federation federation-bark"`.

---

### P3-10 (Review #23d): Non-Blocking FROST Round 3 Semaphore Contention & `TransactionSigned` Race
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/frost_signing.rs:1338-1408, 1830-1840, 2246-2258, 3328-3330`
  - `crates/cdk-federation/src/peer_client.rs:192-203, 233-249`
  - `crates/cdk/src/mint/federation/transaction_state.rs:170-180`
- **Root Cause:** Background Round 3 shares the non-waiting `outbound_admission` semaphore with Round 1/2 (`OutboundAdmissionFull` is non-retryable, aborting active signing and burning nonces), and `record_aggregate_batch` rejects Round 3 once `TransactionSigned` transitions `accepted.state` from `Accepted` to `Signed`.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/frost_signing.rs`: (a) run concurrent signing batches with constrained `private_rest_outbound_concurrency_limit` -> observe Round 1/2 aborting with `OutboundAdmissionFull`; (b) submit `TransactionSigned` before Round 3 reaches signers -> observe 400 `"transaction is not active for signing"`.
- **Cleanest Fix:**
  - Give background Round 3 notifications a dedicated, bounded low-priority semaphore (separate from critical Round 1/2 outbound admission) so best-effort Round 3 can never starve Round 1/2; and allow `record_aggregate_batch` to accept `Signed` state (when the aggregate signature matches the recorded `Signed` transaction's witness) rather than rejecting after `TransactionSigned` applies.
- **Verification:**
  - Both reproductions pass with zero Round 1/2 `OutboundAdmissionFull` aborts and clean Round 3 acceptance after `TransactionSigned`.
  - Run `cargo test -p cdk-federation --all-features -- frost_signing` and `cargo test -p cdk-axum --features "federation federation-bdk" -- frost_signing`.

---

### P3-11 (Review #23e): Durable DKG Sequence Replay Protection Bypassed Post-Restart
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/transport.rs:548-556, 658-699`
  - `crates/cdk-axum/src/federation/private_request.rs:42-56`
  - `crates/cdk-axum/src/federation.rs:427-459`
- **Root Cause:** `from_dkg_sequences` restores `highest_by_sender` with an empty `recent_by_sender`; as soon as one post-restart message (`old_last + 1`) is recorded, any pre-restart message `<= old_last` within the 600s reorder window passes `ensure_sequence_advances`.
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/transport.rs` unit tests: initialize `FederationRestSequenceTracker::from_dkg_sequences([(M1, 1_000_000)])`, accept `1_000_001`, then replay `999_999` (or `1_000_000`) -> confirm `ensure_sequence_advances` currently returns `Ok(())`.
- **Cleanest Fix:**
  - Track a durable floor (`min_sequence_by_sender` / `restored_floor_by_sender`) for DKG sequences loaded via `from_dkg_sequences` and strictly reject any `sequence <= restored_floor` regardless of `recent_by_sender` or reorder window; also reserve/verify sequences atomically inside `sequences` lock where feasible to eliminate concurrent duplicate acceptance.
- **Verification:**
  - Post-restart replay of any sequence `<= old_last` is unconditionally rejected even after newer messages arrive, while legitimate out-of-order messages strictly above `old_last` still work.
  - Run `cargo test -p cdk-common --features federation,test -- transport` and `cargo test -p cdk-axum --features federation -- dkg`.

---

## Final Campaign Sign-Off Checks (After Part 3)

- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-common --features federation,test`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk --features "mint wallet federation federation-bark"`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-federation --all-features`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-bark --features federation-bark`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-frost && cargo test -p cdk-frost-bip32 -p cdk-frost-bark --features cdk-bdk/esplora`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-axum --features "federation federation-bdk federation-bark iroh"`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-sqlite --features federation-bark`
- [x] Local multi-member smokes: `just fed-regtest`, `just fed-regtest-cli-smoke`, `just fed-regtest-cli-smoke-slow-member`
- [x] Standalone isolation check: `python3 scripts/check_standalone_api.py`
- [x] Format & lint: `cargo fmt --all -- --check` and `cargo clippy --all-targets -- -D warnings` across all 13 federation-related crates (`cdk-common`, `cdk-sql-common`, `cdk-sqlite`, `cdk`, `cdk-federation`, `cdk-federation-bark`, `cdk-bark`, `cdk-frost`, `cdk-frost-bip32`, `cdk-frost-bark`, `cdk-axum`, `cdk-mintd`, `cdk-cli`; note: workspace-wide clippy on Rust 1.95 has a single pre-existing unrelated `clippy::manual_is_multiple_of` lint in `crates/cashu/src/nuts/nut16.rs:508`)
