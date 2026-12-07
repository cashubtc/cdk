# Federation Integration Fix Implementation Plan — Round 2

- **Branch:** `fix/federation-review-r2`
- **Audit Baseline:** `63a18163a` (`bls-federation`, post Round 1 campaign `3664379bf..24756f639`)
- **Scope:** 32 confirmed critical, high, and medium-high defects (both regressions/incomplete fixes from Round 1 and newly uncovered pre-existing bugs) across consensus/AlephBFT, value flows, FROST/on-chain BDK custody, Bark/Arkade custody, federated wallet/BLS crypto, and SQLite/PostgreSQL storage.

> [!IMPORTANT]
> **Disclosure & public hygiene (`AGENTS.md`):** Federation is currently undeployed (`docs/federation.md`), and this file is a working implementation plan for the local fixing campaign. Keep public commit messages, PR titles/bodies, and code comments high-level for security-sensitive items, and remove or scrub this working plan before opening a public PR if any finding affects deployed standalone components (e.g., standalone internal MPP settlement in `R2-3-05` or `BlsSecretKey` in `R2-1-06`).

---

## Campaign Workflow

Execute this plan sequentially from **Part 1** → **Part 2** → **Part 3** → **Part 4** → **Final Campaign Sign-Off Checks**.

For **every single item**:

1. **Reproduce first (local deployment / real entry point):** Confirm the finding against the real entry point (multi-member local `cdk-mintd` / `cdk-cli` deployment, `cdk-axum` multi-member live-session harness, or real crate integration harness) and observe the failing reproduction before modifying production code.
2. **Design the cleanest fix:** Fix the underlying invariant rather than patching symptoms. Preserve standalone CDK behavior (`python3 scripts/check_standalone_api.py`), follow `AGENTS.md` lint/style rules (no production `.unwrap()`, `thiserror`, fully qualified `tracing::*`, `RUST_MIN_STACK=16777216`), and keep `cdk-ffi` in sync if any public `cdk` Wallet API changes.
3. **Implement fix + regression test:** Land the minimal clean fix together with deterministic regression test(s) exercising the real entry point (not a bypassed helper).
4. **Confirm locally:** Re-run the reproduction to confirm the fix, plus affected crate tests, `cargo fmt --all -- --check`, and `cargo clippy --all-targets -- -D warnings` on affected crates.
5. **Update this plan & commit:** Check off the item's boxes, backfill the previous/current commit SHA in the Master Status Tracker, and create a focused conventional commit.
6. **Compact context between sections:**
   - **After finishing Part 1:** Summarize Part 1 commits/status and run **`/compact`** before starting Part 2.
   - **After finishing Part 2:** Summarize Part 2 commits/status and run **`/compact`** before starting Part 3.
   - **After finishing Part 3:** Summarize Part 3 commits/status and run **`/compact`** before starting Part 4.

### Local Deployment & Test Harnesses Reference

```bash
# 1. Local multi-member fake-wallet federation (5 members + cdk-cli, fresh ports)
just fed-regtest target/cdk-fed-r2-smoke 5 3 44885
just fed-regtest-cli-smoke target/cdk-fed-r2-cli target/cdk-fed-r2-cli-wallet 5 3 45885
just fed-regtest-cli-smoke-slow-member target/cdk-fed-r2-slow target/cdk-fed-r2-slow-wallet 5 4 46885

# 2. Core crate test commands (use 16 MiB test stack per maintainer guide)
export RUST_MIN_STACK=16777216
cargo test -p cashu
cargo test -p cdk-common --features federation,test
cargo test -p cdk --features "mint wallet federation federation-bark" -- mint::federation
cargo test -p cdk --features "mint wallet federation federation-bark" -- wallet::federation
cargo test -p cdk-federation --all-features
cargo test -p cdk-axum --features "federation federation-bdk federation-bark iroh" -- federation::tests
cargo test -p cdk-bark --features federation-bark
cargo test -p cdk-sqlite --features federation-bark
cargo test -p cdk-frost && cargo test -p cdk-frost-bip32 -p cdk-frost-bark --features cdk-bdk/esplora
```

---

## Master Status Tracker

| ID | Part | Severity | Type | Summary | Reproduced | Fixed | Verified | Commit |
|---|---|---|---|---|---|---|---|---|
| **R2-1-01** | Part 1 | Critical | Pre-existing | Unvalidated Bolt11/Bolt12 `MeltQuote` amount enables 1-of-N Lightning treasury drain | [x] | [x] | [x] | `7ed4ccf50` |
| **R2-1-02** | Part 1 | Critical | Pre-existing | Wallet `create_mint_quote` / `create_melt_quote` returns unverified single-member response & lacks visibility fallback | [x] | [x] | [x] | `6161f869e` |
| **R2-1-03** | Part 1 | Critical | Incomplete P1-01 | Arbitrary-message BIP-340 Schnorr signing oracle in Bark `validate_emergency_exit` | [x] | [x] | [x] | `b858780c8` |
| **R2-1-04** | Part 1 | Critical | Pre-existing | Bark `PaymentSucceeded` evidence certificate signatures & threshold unverified during consensus apply | [x] | [x] | [x] | `0aecd043e` |
| **R2-1-05** | Part 1 | Critical | Pre-existing | `FederationSignedTransaction::validate` strips `script_sig` and omits `self.txid == self.policy_audit.txid` | [x] | [x] | [x] | `4a37cf3d9` |
| **R2-1-06** | Part 1 | Critical | Pre-existing | `FederatedKeyset::validate_inner` interpolates all `n` shares at degree `n-1` instead of verifying degree `< t` (+ zero-scalar BLS gap) | [x] | [x] | [x] | `92639876d` |
| **R2-1-07** | Part 1 | High | Incomplete P1-01 | Bark `validate_lightning_send` multi-input HTLC amplification + unchecked `htlc_expiry`; `validate_refresh` unverified `unlock_hash` | [x] | [x] | [x] | `389362e4d` |
| **R2-1-08** | Part 1 | High | Pre-existing | `FederationRegistry::refresh_with_transport` and `get_mint_info` trust a single member | [x] | [x] | [x] | `b8e70f128` |
| **R2-2-01** | Part 2 | Critical | Regression P2-04 | `Some(None)` wrapping disables `federation_history_start()` on single-op mint & payment-observation apply paths | [x] | [x] | [x] | `0a755dfe7` |
| **R2-2-02** | Part 2 | Critical | Pre-existing | Consensus fork via local wall-clock `unix_time()` in NUT-11 P2PK / NUT-14 HTLC locktime verification during ordered apply | [x] | [x] | [x] | `d4e982e16` |
| **R2-2-03** | Part 2 | Critical | Pre-existing | Automatic AlephBFT session rotation aborts `apply_task` before draining `finalized_units` | [x] | [x] | [x] | `8dd34ef35`, `0ef80e305` |
| **R2-2-04** | Part 2 | Critical | Incomplete P2-01 | Deterministic apply errors unclassified as definitive rejections (`bark_state_error`, `Database(Duplicate)`, `InvalidPaymentRequest`, `ChainObservationStateInvalid`, `InsufficientFunds`, `KeysetRotation`) | [x] | [x] | [x] | `d0a1709fe` |
| **R2-2-05** | Part 2 | High | Incomplete fix | Non-checkpoint startup recovery (`!used_checkpoint`) calls `apply_federation_journal_entries` with `record_definitive_rejections = false` | [x] | [x] | [x] | `40814a3c1` |
| **R2-2-06** | Part 2 | High | Pre-existing | Consensus fork via node-local `self.max_inputs` / `self.max_outputs` during ordered apply | [x] | [x] | [x] | `fcb79d146` |
| **R2-2-07** | Part 2 | High | Pre-existing | PostgreSQL `federation_signature_shares.amount` & core mint `amount` columns are 32-bit `INTEGER` (`INT4`), overflowing on amounts `>= 2^31` | [x] | [x] | [x] | `cf9b1c72b` |
| **R2-2-08** | Part 2 | High | Pre-existing | Live AlephBFT session stopped *after* cross-session catch-up (`UnitSessionMismatch` halt) & completed backup replay quarantined as `ExitedEarly` | [x] | [x] | [x] | `8d516148b` |
| **R2-3-01** | Part 3 | Critical | Incomplete P1-02 | Live on-chain observer skips any deposit whose block differs from `utxo.block` | [x] | [x] | [x] | `70fe4a806` |
| **R2-3-02** | Part 3 | High | Incomplete P1-02 | `chain_observation.rs` pre-liability adoption clears `conflicting_observers` while keeping `Quarantined` & confirmation-index helpers omit `txout`/`allocation` check | [x] | [x] | [x] | `d0966d38c` |
| **R2-3-03** | Part 3 | Critical | Pre-existing | Live payment observer ignores all subsequent deposits/payments on reusable On-chain & BOLT12 mint quotes once `Paid \| Issued` | [x] | [x] | [x] | `284867c2b` |
| **R2-3-04** | Part 3 | High | Pre-existing | Melt rollback (`Pending -> Unpaid \| Failed`) does not retire `Failed`/`Unpaid` observations (+ non-actor `Failed` suppression) | [x] | [x] | [x] | `05d2d6bd8` |
| **R2-3-05** | Part 3 | High | Pre-existing | Internal melt settlement permits partial/MPP Bolt11 melts, bricking Bolt11 mint quotes for 1 sat | [x] | [x] | [x] | `6534b0700` |
| **R2-3-06** | Part 3 | High | Pre-existing | Paid external melts with `total_spent > amount + fee_reserve` (or rounded up via `convert_to_ceil`) cannot finalize | [x] | [x] | [x] | `abfb86dbe` |
| **R2-3-07** | Part 3 | High | Incomplete P2-02 | `apply_federation_melt` commits `Applied` before checking `verify_completed_federation_melt_operation` | [x] | [x] | [x] | `55a926163` |
| **R2-3-08** | Part 3 | Med-High | Pre-existing | `cache_post_melt_custom` unconditionally caches non-terminal `Pending` / `Failed` responses | [x] | [x] | [x] | `891fb742b` |
| **R2-4-01** | Part 4 | Critical | Regression P1-01 | Bark `SigningAttemptAdvanced` retries permanently fail on `IncomingClaim`, `LightningSend`, and `EmergencyExit` | [x] | [x] | [x] | `4799b37dd` |
| **R2-4-02** | Part 4 | High | Regression P3-08 | Follower `post_bark_receive_secret` allows overwriting consensus-accepted receive secret -> permanent `ProjectionInvalid` halt | [x] | [x] | [x] | `0762e1f30` |
| **R2-4-03** | Part 4 | High | Pre-existing | Bark `select_recovery_step`, `reconcile_maintenance`, and actor failover (`intent.actor`/`plan.actor` vs `action.actor`) deadlock recovery & payments | [x] | [x] | [x] | `a121d107b` |
| **R2-4-04** | Part 4 | Medium | Pre-existing | `validate_bark_recovery_package_set` does not bind `package.parent` to `plan.artifacts` | [x] | [x] | [x] | `fcfda4878` |
| **R2-4-05** | Part 4 | High | Pre-existing | Missing caller authorization on on-chain FROST signing and Bark recovery endpoints (1-of-N nonce-burn DoS) | [x] | [x] | [x] | `68c2bf976` |
| **R2-4-06** | Part 4 | High | Gap in P3-11 | `sequence as i64` in `set_federation_dkg_member_sequence` bricks member startup & bypasses monotonicity | [x] | [x] | [x] | `ba5c41555` |
| **R2-4-07** | Part 4 | Medium | Pre-existing | `FederationFrostDkgRound2Request::decode_package` omits inner `package.sender() == self.sender` check | [x] | [x] | [x] | `b39001188` |
| **R2-4-08** | Part 4 | High | Pre-existing | Lost-wakeup race in `FederationOperationNotifications::register_waiter` / `wait` | [x] | [x] | [x] | `df7ca367e` |

---

## Part 1 — Critical Direct Theft, Signing Oracles & Custody Integrity

> **Context compaction gate:** After completing and committing `R2-1-08`, pause and run `/compact` before starting Part 2.

---

### R2-1-01 (Review #1): Unvalidated Bolt11/Bolt12 `MeltQuote` Amount Enables 1-of-N Lightning Treasury Drain
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/operation.rs:648-696` (`FederationMeltQuoteOperation::into_melt_quote`)
  - `crates/cdk/src/mint/melt/mod.rs:73-123` (`ensure_melt_quote_matches_request`)
  - `crates/cdk/src/mint/federation/configuration_and_admission.rs:819-834` (`validate_federated_melt_quote_submission`)
  - `crates/cdk-common/src/payment.rs:378-409` (`OutgoingPaymentOptions::from_melt_quote_with_fee`)
- **Root Cause:** `into_melt_quote` and `ensure_melt_quote_matches_request` never validate `response.amount()` against the Bolt11 invoice's `amount_milli_satoshis()`, `MeltOptions::Amountless`/`Mpp`, or Bolt12 `offer.amount()`. A single Byzantine member submits a 10M-sat invoice with `response.amount = 1 sat`, melts with `1 sat + fee_reserve` of ecash, and outgoing payment dispatch pays the full 10M-sat invoice.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/melt.rs`: construct a `FederationMeltQuoteOperation` with a 10,000-sat Bolt11 invoice and `response.amount = 1 sat` (and a Bolt12 offer with mismatched amount), apply it through `apply_federation_journal_entries`, and confirm consensus currently accepts and persists the 1-sat quote.
- **Cleanest Fix:**
  - In `FederationMeltQuoteOperation::into_melt_quote`: for `Bolt11` (when `unit` is `Sat`/`Msat`), compute the authoritative expected amount from `MeltOptions::Mpp`/`Amountless` or `bolt11.amount_milli_satoshis()` (converting via ceiling/exact unit rules matching `Mint::get_bolt11_melt_quote`) and reject any `response.amount()` mismatch with `Error::IncorrectQuoteAmount` (or `Error::AmountUndefined` if amountless without `options`); do the same for `Bolt12` offers with fixed `Amount::Bitcoin { amount_msats }` or `MeltOptions::Amountless`.
  - Also enforce a defensive amount check in `OutgoingPaymentOptions::from_melt_quote_with_fee` (or before invoking `make_payment`) for Bitcoin units so outgoing dispatch can never pay an invoice exceeding `quote.amount()`.
- **Verification:**
  - Reproduction test fails with `IncorrectQuoteAmount` before persistence for both Bolt11 and Bolt12 mismatches; valid Bolt11/Bolt12/MPP/amountless quotes continue to pass.
  - Run `cargo test -p cdk-common --features federation,test` and `cargo test -p cdk --features "mint wallet federation" -- mint::federation`.

---

### R2-1-02 (Review #2): Wallet `create_mint_quote` / `create_melt_quote` Trusts Unverified Single-Member Response & Lacks Visibility Fallback
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/wallet/federation.rs:1516-1653, 2088-2111`
- **Root Cause:** `mint_quote_visibility_check` and `melt_quote_visibility_check` fetch a threshold-agreed `visible_response`, compare only `method` and `quote`, discard `visible_response`, and return the single coordinator's unverified `response`. Furthermore, visibility verification runs outside `create_quote_with_fallback`, so a Byzantine coordinator returning a fake `quote_id` DoSes quote creation without falling back to honest members.
- **Reproduction Strategy:**
  - In `crates/cdk/src/wallet/federation/tests/quote_status.rs`: (a) configure Member 1 to create a real consensus quote `Q` with honest invoice `lnbc_honest` but return `request = lnbc_attacker` from `post_mint_quote` (and spoof `amount`/`fee_reserve` on `post_melt_quote`) -> confirm `create_mint_quote` currently returns `lnbc_attacker`; (b) configure Member 1 to return a nonexistent fake `quote_id` while Members 2..N are healthy -> confirm `create_mint_quote` fails instead of falling back to Member 2.
- **Cleanest Fix:**
  - Have `mint_quote_visibility_check` / `melt_quote_visibility_check` verify full canonical quote agreement against the threshold-agreed `visible_response` (or return the threshold-agreed `visible_response` directly after verifying it matches `request` — `method`, `unit`, `request`, `amount`, `pubkey`, etc.).
  - Move threshold visibility verification inside the member-attempt loop (or allow controlled fallback when the coordinator's returned quote is never visible to threshold / disagrees with threshold), ensuring we never create duplicate quotes when a quote *is* visible to threshold while still falling back if Member 1 lied with a nonexistent/mismatched quote.
- **Verification:**
  - Both reproductions pass: tampered Member 1 response is rejected or superseded by threshold consensus, and fake-quote Member 1 falls back cleanly to an honest member.
  - Run `cargo test -p cdk --features "mint wallet federation" -- wallet::federation`.

---

### R2-1-03 (Review #3): Arbitrary-Message BIP-340 Schnorr Signing Oracle in Bark `validate_emergency_exit` (Incomplete P1-01)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/signing_validation.rs:919-979` (`validate_emergency_exit`)
  - `crates/cdk-federation/src/frost_signing.rs:2919-2926` (`validate_bark_authorization`)
  - `crates/cdk-bark/src/runtime/maintenance.rs` (exit drain signing path)
- **Root Cause:** `validate_emergency_exit` slices the trailing 32-byte `sighash` directly out of caller-supplied `inner_auth` without parsing any drain transaction, verifying outputs pay `plan.emergency_exit_request().destination_script`, or recomputing the BIP-341 Taproot script-path sighash.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/signing_validation.rs` (unit test) and `crates/cdk-axum/src/federation/tests/frost_signing.rs`: given an accepted `EmergencyExit` plan, craft `inner_auth` with an arbitrary 32-byte message (representing a sighash paying an attacker address) and `[xonly_derived_key, 0x00]` -> confirm `validate_bark_signing_transcript` currently returns `Ok(...)`.
- **Cleanest Fix:**
  - Inspect how `bark-wallet` (`rev 8d1eda6`) builds `UNILATERAL_EXIT_DOMAIN` (`bark/src/vtxo/signing.rs:96-131` and `build_exit_drain`).
  - Carry the canonical unsigned drain transaction + prevout/exit tapleaf script + control block in the authorization/transcript (or verify the exact Bark `build_exit_drain` sighash derivation from the drain tx & `plan.inputs` / `plan.emergency_exit_request().destination_script` / `plan.external_amount`), verify every input matches `plan.inputs`, verify the sole destination output pays `destination_script` with `value >= plan.external_amount` (or fee-bounded `inputs_sum - fee_bound`), parse the tapscript + control block to verify they match the VTXO's `DelayedSign` exit clause for `derived_key`, and independently recompute the exact BIP-341 Taproot script-path sighash to compare with `typed.message`.
  - Note: if `bark-wallet` itself constructs `inner_auth` without the drain tx bytes, either pass the drain tx alongside in `FederationBarkFrostAuthorization` / side-channel payload bound into the authorization commitment, or check exact `bark/src/vtxo/signing.rs` layout first so the fix works cleanly without needing an upstream `bark` fork unless unavoidable.
- **Verification:**
  - Arbitrary 32-byte sighashes and attacker-destination drain transactions are rejected; legitimate emergency exit drain signing still passes end-to-end.
  - Run `cargo test -p cdk-bark --features federation-bark` and `cargo test -p cdk-axum --features "federation federation-bark" -- frost_signing`.

---

### R2-1-04 (Review #4): Bark `PaymentSucceeded` Evidence Certificate Signatures & Threshold Never Verified During Consensus Apply
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/projection.rs:1190-1214` (`validate_federation_bark_operation_submission`, `PaymentSucceeded`)
  - `crates/cdk/src/mint/federation/application.rs:892-928, 2843-2932` (`apply_federation_bark`)
  - `crates/cdk/src/mint/federation/configuration_and_admission.rs:947-973` (`validate_bark_evidence_certificate`)
- **Root Cause:** `validate_bark_evidence_certificate` runs on local HTTP admission only, not on AlephBFT peer units. During `apply_federation_bark`, `projection.rs:1190-1214` validates `certificate.binding` fields against `plan` but omits `certificate.verify(config.public_config(), required)?`. Forged signatures from a single Byzantine peer settle the melt quote and mark HTLC VTXOs `Spent`.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/bark_melt.rs` (or `crates/cdk/src/mint/federation/tests/`): finalize a `PaymentSucceeded` transition carrying an `EvidenceCertificate` with invalid/forged signatures (`[1; 64]`) directly into `apply_federation_journal_entries` (simulating a Byzantine AlephBFT peer unit) -> confirm honest nodes currently accept it and settle the melt quote.
- **Cleanest Fix:**
  - Call `certificate.verify(config.public_config(), required)?` inside `projection.rs:1190-1214` using `signature_threshold.max(payment_verification_policy(MeltQuote).required_matching_observations())`, AND verify any `EvidenceCertificate` carried on any `FederationBarkOperation` consistently in `apply_federation_bark` (check `PaymentFailed` / `ReceiveClaimed` / `EvidenceCertificate` too so no transition variant is missed!).
- **Verification:**
  - Forged/under-threshold certificates on `PaymentSucceeded` (and every other certificate-bearing Bark transition) are rejected during consensus apply; valid quorum certificates still pass.
  - Run `cargo test -p cdk --features "mint wallet federation federation-bark"` and `cargo test -p cdk-axum --features "federation federation-bark" -- bark`.

---

### R2-1-05 (Review #5): `FederationSignedTransaction::validate` Strips `script_sig` and Omits `self.txid == self.policy_audit.txid`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/transaction_proposal.rs:1336-1384` (`FederationSignedTransaction::validate`)
- **Root Cause:** `validate()` clears both `input.script_sig` and `input.witness` before comparing `unsigned == proposal.unsigned_transaction`, and never asserts `self.txid == self.policy_audit.txid` or `input.script_sig.is_empty()`. A Byzantine member observing valid BIP-340 signatures can inject non-empty `script_sig` bytes and submit `TransactionSigned` first, locking an unbroadcastable malleated tx and stranding UTXOs.
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/transaction_proposal.rs` unit tests: take a valid signed transaction, insert `vec![0x01]` into `input[0].script_sig`, recompute `signed.txid = tx.compute_txid()`, and call `signed.verify_signatures(&proposal)` -> confirm it currently returns `Ok(())`.
- **Cleanest Fix:**
  - In `FederationSignedTransaction::validate`:
    1. Require `self.txid == self.policy_audit.txid`.
    2. Require `transaction.input.iter().all(|input| input.script_sig.is_empty())`.
    3. Strip **only** `input.witness.clear()` (never `input.script_sig = ScriptBuf::new()`) before comparing `unsigned != proposal.unsigned_transaction`.
- **Verification:**
  - Reproduction test rejects malleated `script_sig` and mismatched `txid`; all existing signed-transaction and FROST signing tests pass.
  - Run `cargo test -p cdk-common --features federation,test -- transaction_proposal` and `cargo test -p cdk-axum --features "federation federation-bdk" -- frost_signing`.

---

### R2-1-06 (Review #13): `FederatedKeyset::validate_inner` Interpolates All `n` Shares at Degree `n-1` Instead of Verifying Degree `< t` (+ Zero-Scalar BLS Gap)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/config.rs:557-621` (`FederatedKeyset::validate_inner`)
  - `crates/cashu/src/nuts/nut01/bls.rs:67-78, 99-103, 170-174, 376-388, 613-636, 816-833`
- **Root Cause:** `validate_inner` passes all `n` shares to `aggregate_public_key_shares(t, &shares)`, which computes degree-`(n-1)` Lagrange coefficients over all `n` shares without verifying they lie on a degree-`(t-1)` polynomial. Additionally, `BlsSecretKey::from_bytes` / `BlsSecretKeyShare::from_bytes` accept `[0; 32]` (`Scalar::zero()`), allowing construction of identity `G1`/`G2` points.
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/config.rs` tests: construct a 3-of-5 `FederatedKeyset` whose 5 public shares come from a degree-4 polynomial (e.g. perturb `P_5` by `+G2` and `P_1` by `-(λ_5/λ_1) G2` so all-5 interpolation still equals `aggregate_key`) -> confirm `validate()` currently returns `Ok(())` even though `[P_1, P_2, P_3]` interpolates to a different key.
  - In `crates/cashu/src/nuts/nut01/bls.rs` tests: call `BlsSecretKey::from_bytes(&[0u8; 32])` and `BlsSecretKeyShare::from_bytes(&[0u8; 32])` -> confirm both currently return `Ok`.
- **Cleanest Fix:**
  - Add `verify_threshold_public_key_shares(threshold, &shares, expected_aggregate_key)` in `cashu::nuts::nut01::bls`: interpolate the first `t` shares at `x = 0` to verify `== expected_aggregate_key`, AND for every remaining share `(x_j, P_j)` (`j >= t`), evaluate the Lagrange interpolation of the first `t` shares at `x = x_j` and verify `== P_j`. Call it from `FederatedKeyset::validate_inner`.
  - Reject `Scalar::zero()` in `BlsSecretKey::from_bytes`, `BlsSecretKeyShare::from_bytes`, and `trusted_dealer_keygen` (re-sampling / rejecting zero secret or zero evaluated share), and verify non-identity in `public_key_g2()` / `mul()`.
- **Verification:**
  - Degree-`(n-1)` keyset and zero-scalar reproductions are rejected; valid `t`-of-`n` keysets pass.
  - Run `cargo test -p cashu -- bls` and `cargo test -p cdk-common --features federation,test`.

---

### R2-1-07 (Review #15): Bark `validate_lightning_send` Multi-Input HTLC Amplification + Unchecked `htlc_expiry`; `validate_refresh` Unverified `unlock_hash` (Incomplete P1-01)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/signing_validation.rs:483-547` (`validate_lightning_send`)
  - `crates/cdk-bark/src/signing_validation.rs:869-914` (`validate_refresh` -> `ROUND_FORFEIT_DOMAIN`)
- **Root Cause:**
  1. `validate_lightning_send` checks `htlc_sum <= plan.external_amount + plan.fee_amount` independently per input, allowing a Byzantine actor with `N` inputs to put up to `N * (external_amount + fee_amount)` into HTLCs (draining change).
  2. `policy.htlc_expiry` is never checked against `plan.expires_at`, letting a Byzantine actor set `u32::MAX` and break on-chain expiry refund.
  3. `ROUND_FORFEIT_DOMAIN` in `validate_refresh` accepts an unverified caller-supplied `unlock_hash`, allowing 1 Byzantine actor + Ark server to forfeit all refreshing VTXOs with no replacement output.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/signing_validation.rs` unit tests: (a) 2-input `LightningSend` plan where both inputs route full `external_amount + fee_amount` into `ServerHtlcSend` (zero change) -> confirm currently accepted; (b) `ServerHtlcSend` with `htlc_expiry = u32::MAX != plan.expires_at` -> confirm currently accepted; (c) `Refresh` `ROUND_FORFEIT_DOMAIN` with arbitrary `unlock_hash` -> confirm currently accepted.
- **Cleanest Fix:**
  - In `validate_lightning_send`:
    - Require `u64::from(policy.htlc_expiry) == plan.expires_at`.
    - Deterministically compute the exact expected per-input `(htlc_amount, change_amount)` split across `plan.inputs` in canonical order (matching `bark-wallet`'s exact deterministic split for `plan.external_amount + plan.fee_amount`) and verify the signed Arkoor destinations for `input_vtxo` match that exact single expected split!
  - In `validate_refresh`: check what Bark places in the `ROUND_FORFEIT_DOMAIN` transcript (`bark/src/vtxo/signing.rs`) and bind `unlock_hash` to the verified round output leaf VTXO (checking output pubkey == `plan.outputs[0]` derived key, value == expected net amount, and leaf hashlock == `unlock_hash`).
- **Verification:**
  - All 3 exploit tests are rejected; legitimate multi-input Bark sends and refreshes pass.
  - Run `cargo test -p cdk-bark --features federation-bark` and `cargo test -p cdk-axum --features "federation federation-bark" -- bark`.

---

### R2-1-08 (Review #22): `FederationRegistry::refresh_with_transport` & `get_mint_info` Trust a Single Member
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/wallet/federation/registry.rs:482-532, 595-651` (`discover`, `validate_discovered`, `refresh_with_transport`)
  - `crates/cdk/src/wallet/federation.rs:2447-2487` (`get_mint_info`)
- **Root Cause:** `derive_federation_id` does not commit to `keysets` or `setup_transcript`. `refresh_with_transport` queries a single member (`local_mint_url`), sees matching `federation_id`, and overwrites the persisted config without querying any other member — letting 1 Byzantine member strip `setup_transcript` or inject fake keysets and brick the wallet. Likewise, `get_mint_info` returns the first member's `MintInfo` without threshold agreement on `nut04`/`nut05` methods/limits/fees/`disabled`.
- **Reproduction Strategy:**
  - In `crates/cdk/src/wallet/federation/tests/`: (a) serve a fabricated `FederationConfig` (same `federation_id`, bogus active keyset / `setup_transcript: None`) from Member 1 while Members 2..N serve the honest config -> call `refresh_with_transport` -> confirm it currently overwrites the wallet config with Member 1's fake config; (b) serve `nut04.disabled = true` from Member 1 while Members 2..N serve `disabled = false` -> call `get_mint_info` -> confirm it returns `disabled = true`.
- **Cleanest Fix:**
  - In `refresh_with_transport` (and `discover` once a roster is discovered): fan out `/federation/v1/config` + `/v1/info` across roster members and require `signature_threshold` matching validated configs (matching `config_digest()`), and enforce monotonic upgrade invariants against the previously persisted config (never strip `setup_transcript`, never mutate or remove previously trusted keysets).
  - In `get_mint_info`: collect responses across members and require threshold agreement on consensus-critical `nuts` fields (or group by canonical `MintInfo` view / intersect verified capabilities), skipping invalid/outlier single members.
- **Verification:**
  - Single Byzantine member can neither poison `refresh_with_transport` nor spoof `get_mint_info`.
  - Run `cargo test -p cdk --features "mint wallet federation" -- wallet::federation`.

---

## Part 2 — Critical Consensus Forks, Permanent Halts & Recovery Bugs

> **Context compaction gate:** Run `/compact` after Part 1 before starting Part 2; after completing and committing `R2-2-08`, pause and run `/compact` before starting Part 3.

---

### R2-2-01 (Review #9): `Some(None)` Wrapping Disables `federation_history_start()` on Single-Op Mint & Payment-Observation Apply Paths (Regression P2-04)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:3441-3536, 3885-3919`
  - Callers: `apply_federation_mint` (`:4123`), `apply_federation_mint_quote` (`:3602`), `apply_federation_mint_quote_payment` (`:3866`), `apply_federation_bark` (`:2967`)
- **Root Cause:** `federation_mint_payment_evidence_covers_amount` and `apply_mint_payment_observations_to_quote` pass `None` (`Option<u64>`) which is wrapped into `Some(None)` (`Option<Option<u64>>`), causing `federation_melt_applied_before_with_history_start` to skip `self.federation_history_start()` and return `Ok(false)` for pre-checkpoint/pruned internal melts — diverging from `apply_prepared_batch_segment`.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/state_transfer.rs`: after installing a checkpoint state transfer covering an internal melt-to-mint settlement (so `history_start == Some(N)`), apply a post-checkpoint `Mint(Q)` via single-op replay (`apply_federation_journal_entry_for_replay`) vs batch apply -> confirm single-op replay currently rejects with `UnpaidQuote` while batch apply succeeds (`Applied`).
- **Cleanest Fix:**
  - Preload `let history_start = self.federation_history_start().await?;` before opening `tx` in `apply_federation_mint`, `apply_federation_mint_quote`, `apply_federation_mint_quote_payment`, and `apply_federation_bark`, and change `preloaded_history_start` to a non-ambiguous `Option<u64>` (eliminating the error-prone `Option<Option<u64>>` double-option entirely!).
- **Verification:**
  - Batch apply, single-op replay, and Bark apply all agree on `Applied` and `amount_paid` across state-transfer/pruned history boundaries.
  - Run `cargo test -p cdk --features "mint wallet federation federation-bark" -- mint::federation` and `cargo test -p cdk-axum --features "federation federation-bark" -- state_transfer`.

---

### R2-2-02 (Review #10): Consensus Fork via Local Wall-Clock `unix_time()` in NUT-11 P2PK / NUT-14 HTLC Locktime Verification During Ordered Apply
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:1806, 4249`
  - `crates/cdk/src/mint/melt/mod.rs:1421`
  - `crates/cashu/src/nuts/nut11/mod.rs:178, 294`
  - `crates/cashu/src/nuts/nut14/mod.rs:146, 324`
  - `crates/cdk-common/src/federation/operation.rs` (Swap / Melt envelope)
- **Root Cause:** Ordered `Swap` and `Melt` application invokes `verify_spending_conditions()`, which reads local host wall-clock `unix_time()`. Live peers with clock skew/latency diverge (`Applied` vs definitive `Rejected`), and any catching-up member replaying a rejected locktime spend after `locktime` passes applies it as `Applied` — deterministically forking.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/swap.rs` (and `melt.rs`): create a P2PK/HTLC proof with a refund `locktime = now + 2s`, finalize a refund-path `Swap` and apply on Member A before `locktime` (records `Rejected`), wait until `now >= locktime`, then replay the exact same journal entry on Member B -> confirm Member B records `Applied` and diverges in `application_digest` / `materialized_state_digest`.
- **Cleanest Fix:**
  - Add deterministic `verify_spending_conditions_at(now: u64)` (or `verify_p2pk_at` / `verify_htlc_at` / `verify_sig_all_*_at`) in `cashu` (keeping existing `verify_*()` calling `*_at(unix_time())` for zero breaking API changes).
  - Bind a deterministic consensus evaluation timestamp into `FederationSwapOperation` and `FederationMeltOperation` (e.g., `evaluation_time: Option<u64>` populated at submission/admission time and bounded within a sanity drift window at HTTP admission, or derived deterministically from the ordered operation/unit metadata; check whether `FederationOperation` wire compatibility with existing tests requires `#[serde(default)]` and validate cleanly). Every member — live or replaying years later — evaluates locktimes against the exact same consensus timestamp!
  - Verify `scripts/check_standalone_api.py` stays green.
- **Verification:**
  - Replay reproduction produces identical `Rejected` (or `Applied`) outcome and identical materialized digest regardless of when Member B replays the journal entry.
  - Run `cargo test -p cashu`, `cargo test -p cdk --features "mint wallet federation" -- mint::federation`, and `python3 scripts/check_standalone_api.py`.

---

### R2-2-03 (Review #11): Automatic AlephBFT Session Rotation Aborts `apply_task` Before Draining `finalized_units`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/aleph_bft_session.rs:334-342, 752-766, 1305-1328, 1755-1804`
  - `crates/cdk-federation/src/aleph_bft_runtime.rs:879-915`
  - `crates/cdk-federation/src/operation_pipeline.rs:1564-1580`
- **Root Cause:** When `run_session` completes `max_round`, `rotate_federation_aleph_bft_completed_live_session_with_options_and_transport` immediately advances `consensus` to `next_session` without waiting for `finalized_units` to drain or acquiring the operation lock, then calls `handle.shutdown_for_rotation()` → `self.apply_task.abort()`, dropping buffered finalized units and forking the member.
- **Reproduction Strategy:**
  - In `crates/cdk-federation/src/aleph_bft_session.rs` (or `crates/cdk-axum/src/federation/tests/`): enqueue a finalized unit into `finalized_units` while `apply_task` is delayed/in-flight, trigger completed-session rotation -> confirm the trailing finalized unit is dropped and `consensus.session` advances without applying it.
- **Cleanest Fix:**
  - Introduce a graceful drain sequence in `shutdown_for_rotation()`:
    1. Stop/await `session_task` (which drops `finalized_units` sender once `run_session` exits) and abort non-apply support tasks (`network_pump_task`, etc.).
    2. **Await `apply_task` to natural completion** (bounded only by stop token / shutdown cancellation, NOT immediately aborted!) so every finalized unit emitted by `completed_session` is durably persisted and applied.
    3. **Only after** `apply_task` finishes draining `completed_session`, acquire the operation/consensus locks and call `begin_aleph_bft_session_requeue_pending_finalization(next_session)` and start `next_session`.
- **Verification:**
  - Delayed `apply_task` drains 100% of trailing units before `next_session` begins; zero dropped operations and identical journal digests across rotating members.
  - Run `cargo test -p cdk-federation --all-features -- aleph` and `cargo test -p cdk-axum --features federation -- aleph`.

---

### R2-2-04 (Review #12): Deterministic Apply Errors Unclassified as Definitive Rejections -> Permanent Federation Halt (Incomplete P2-01)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/error.rs:920-1104` (`Error::is_definitive_failure`)
  - `crates/cdk/src/mint/federation/mod.rs:41-50` (`is_definitive_federation_apply_rejection`)
  - `crates/cdk/src/mint/federation/projection.rs:49-51` (`bark_state_error`)
  - `crates/cdk/src/mint/federation/application.rs:2555, 3587, 3804-3818, 3966, 3993, 4005`
  - `crates/cdk/src/mint/melt/shared.rs:1560`
  - `crates/cdk-common/src/federation/operation.rs:2188` (`KeysetRotation` authorization)
- **Root Cause:** Six reachable deterministic apply errors return `false` from `is_definitive_federation_apply_rejection`, marking entries `Failed` and permanently halting AlephBFT across restarts: (a) `bark_state_error` returns `Error::Custom(_)`; (b) `add_mint_quote` / `update_mint_quote` `Database(Duplicate)` on duplicate `request`/`request_lookup_id`/`payment_id`; (c) `Error::InvalidPaymentRequest`; (d) `FederationError::ChainObservationStateInvalid`; (e) `Error::InsufficientFunds`; (f) `KeysetRotation` single-member authorization + missing local share errors.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/aleph_value_flow.rs` (and `bark_melt.rs`): finalize and apply via `apply_federation_journal_entries_batch(..., true)` each of: (1) duplicate `mint_quote.request` with fresh `quote_id`; (2) `InvalidPaymentRequest` on mismatched `MeltQuote`; (3) forged on-chain `MintQuotePayment` hitting `ChainObservationStateInvalid`; (4) invalid Bark transition hitting `bark_state_error`; (5) `KeysetRotation` with unprovisioned/invalid keyset -> confirm they currently return `Err(...)` and mark `Failed` instead of `Rejected`.
- **Cleanest Fix:**
  - Replace `bark_state_error` (`Error::Custom`) with a dedicated definitive `FederationError::BarkStateInvalid { reason: String }` (included in `is_definitive_failure()`).
  - Map `database::Error::Duplicate` in `add_mint_quote` / `update_mint_quote` to deterministic domain errors (`Error::DuplicatePaymentId` / `FederationError::OperationStateInvalid`).
  - Add `Error::InvalidPaymentRequest`, `Error::InsufficientFunds`, `Error::AmountUndefined`, `Error::Bolt12parse`, `Error::IncorrectQuoteAmount`, and `FederationError::ChainObservationStateInvalid` to `Error::is_definitive_failure()` (verify no transient/storage error is included!).
  - For `KeysetRotation`: verify `setup_transcript` / threshold quorum authorization (or deterministic keyset validation) before touching local secret shares, and classify invalid keyset rotation operations as definitive rejections (while keeping genuine missing-local-provisioning on a valid quorum-approved rotation cleanly surfaced as an operator/node error rather than triggerable by 1 Byzantine member).
- **Verification:**
  - All 6 triggers record `FederationApplicationState::Rejected` cleanly and advance `application_next_index` without halting consensus.
  - Run `cargo test -p cdk-common --features federation,test`, `cargo test -p cdk --features "mint wallet federation federation-bark"`, and `cargo test -p cdk-axum --features "federation federation-bdk federation-bark" -- aleph_value_flow`.

---

### R2-2-05 (Review #16): Non-Checkpoint Startup Recovery (`!used_checkpoint`) Calls `apply_federation_journal_entries` with `record_definitive_rejections = false`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/bootstrap.rs:626-635`
  - `crates/cdk-federation/src/mint_state.rs:897-905` (`accepted_federation_journal_entries`)
- **Root Cause:** When restarting before any checkpoint exists (`!used_checkpoint`), `bootstrap.rs:630` calls `mint.apply_federation_journal_entries(&entries_to_apply)` which passes `record_definitive_rejections = false` and skips `Failed` entries. Any unapplied deterministically-rejected entry causes an infinite startup crash loop.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/recovery.rs`: persist an `Accepted` (unapplied) double-spend `Swap` journal entry into a fresh pre-checkpoint SQLite DB, then call `create_federation_runtime_state(&mint)` -> confirm startup currently fails with `TokenAlreadySpent`.
- **Cleanest Fix:**
  - In `bootstrap.rs:627-635`: collect all non-terminal entries (`Accepted | Failed`) in index order, apply them with `mint.apply_federation_journal_entries_batch(&entries_to_apply, true).await?` (or `repair_application` shared helper!), and update `consensus` with each entry's resulting terminal status (`Applied` or `Rejected`, reading from the persisted journal/outcomes).
- **Verification:**
  - Pre-checkpoint restart cleanly marks the unapplied double-spend entry `Rejected`, updates `consensus`, and boots healthy.
  - Run `cargo test -p cdk-axum --features federation -- recovery` and `cargo test -p cdk-federation --all-features`.

---

### R2-2-06 (Review #20): Consensus Fork via Node-Local `self.max_inputs` / `self.max_outputs` During Ordered Apply
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:1810, 1839, 4036, 4256, 4956`
  - `crates/cdk/src/mint/melt/mod.rs:1387, 1412`
  - `crates/cdk-common/src/federation/operation.rs` (constants / `validate_pure`)
- **Root Cause:** `self.max_inputs` and `self.max_outputs` are node-local config values absent from `FederationConfig`, yet enforced during ordered consensus apply. Members with different local limits diverge (`Applied` vs `Rejected(MaxOutputsExceeded)`).
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/swap.rs`: configure Member A with `max_outputs = 2` and Member B with `max_outputs = 10`, apply a finalized 4-output `Swap` on both -> confirm Member A rejects (`MaxOutputsExceeded`) while Member B applies (`Applied`).
- **Cleanest Fix:**
  - Define deterministic federation consensus bounds (e.g. `FEDERATION_MAX_INPUTS` / `FEDERATION_MAX_OUTPUTS` constants or fields in `FederationConfig` / `FederationLimits`, enforced identically in `validate_pure` and during ordered federation apply), keeping node-local `self.max_inputs` / `self.max_outputs` only at local HTTP admission (before consensus submission) or in standalone mint mode.
- **Verification:**
  - Both members produce identical `Applied` (or identical `Rejected`) outcomes regardless of local `max_inputs`/`max_outputs` differences.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation`.

---

### R2-2-07 (Review #21): PostgreSQL `federation_signature_shares.amount` & Core Mint `amount` Columns Are 32-Bit `INTEGER` (`INT4`)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-sql-common/src/mint/migrations/postgres/20260712000000_create_federation_schema.sql:164`
  - `crates/cdk-sql-common/src/mint/migrations/postgres/1_initial.sql` (amount/expiry `INTEGER` columns)
  - `crates/cdk-postgres/src/value.rs:89, 125`
- **Root Cause:** `federation_signature_shares.amount` (and legacy `proof.amount`, `blind_signature.amount`, `mint_quote.amount`, `melt_quote.amount`, `expiry`) use 32-bit `INTEGER` (`INT4`) in PostgreSQL while Rust `Amount` is `u64` bound as `i64`. `cdk-postgres` executes `i32::try_from(*i)?` and fails on any denomination/amount `>= 2^31` (e.g., `2^31` msat ≈ 0.0215 BTC), permanently halting Postgres members while SQLite members succeed.
- **Reproduction Strategy:**
  - Inspect all `INTEGER` amount/timestamp columns across `crates/cdk-sql-common/src/mint/migrations/postgres/` and write a schema/migration verification test in `crates/cdk-sql-common` (plus `cdk-postgres` value-binding test for `INT8` vs `INT4` with `2_147_483_648_i64`) confirming `INT4` rejects `1_u64 << 31` while `BIGINT` accepts it.
- **Cleanest Fix:**
  - Add a new PostgreSQL migration under `crates/cdk-sql-common/src/mint/migrations/postgres/` (never editing previously applied migrations per `docs/code-review.md`!) altering `federation_signature_shares.amount` (and core `proof.amount`, `blind_signature.amount`, `mint_quote.amount`, `melt_quote.amount`, `expiry` / `created_time` / `paid_time` where `INTEGER`) to `BIGINT` (`ALTER TABLE ... ALTER COLUMN ... TYPE BIGINT`), and verify migration registration in `crates/cdk-sql-common/src/mint/mod.rs`.
- **Verification:**
  - Migration compiles, parses cleanly, and all `cdk-sql-common` / `cdk-sqlite` / `cdk-postgres` compile & unit tests pass (run live Postgres test if Postgres is available locally; note explicitly in report if not).

---

### R2-2-08 (Review #28): Live AlephBFT Session Stopped *After* Cross-Session Catch-Up (`UnitSessionMismatch` Halt) & Completed Backup Replay Quarantined as `ExitedEarly`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/sync_loop.rs:1515-1607`
  - `crates/cdk-federation/src/aleph_bft_session.rs:752-763, 1355-1364, 1834-1846`
- **Root Cause:**
  1. `sync_once_from_member` stops the outdated live session at `:1606` *after* `catch_up_state_to_checkpoint_from_member` advances `consensus.session` to `S+1`, allowing the old `apply_task` to hit `UnitSessionMismatch` and permanently halt the node.
  2. When replaying a backup of an already-completed session (`max_round`), `run_session` returns `Ok(())` without writing new chunks (`persisted_chunks == backup_chunks_at_start`), which `:756` misclassifies as `ExitedEarly`, causing `completion_watcher_task` to quarantine (delete) the valid backup instead of rotating to `session + 1`.
- **Reproduction Strategy:**
  - In `crates/cdk-federation/src/aleph_bft_session.rs` / `crates/cdk-axum/src/federation/tests/`: (a) deliver a stale session-`S` finalized unit to `apply_task` after `consensus.session` advanced to `S+1` -> confirm it currently halts instead of stopping cleanly; (b) replay a completed-session backup where `persisted_chunks == backup_chunks_at_start` and `run_session` returns `Ok(())` -> confirm it currently emits `ExitedEarly` and quarantines the backup.
- **Cleanest Fix:**
  - In `sync_loop.rs`: stop any running live AlephBFT session *before* entering cross-session catch-up / checkpoint promotion, and in `run_federation_aleph_bft_finalized_unit_apply_loop` treat `UnitSessionMismatch { expected, found } if found < expected` as a clean stale-session exit rather than `FinalizedPayloadApplyFailed` halt.
  - In `aleph_bft_session.rs:756`: classify clean `Ok(())` return from `run_session` as `Completed` when `backup_writer.persisted_chunks() > backup_chunks_at_start || backup_chunks_at_start > 0` (i.e. whenever the session either wrote new chunks or cleanly replayed an already-persisted backup to completion without error; preserve `ExitedEarly` only for zero-chunk degenerate exits).
- **Verification:**
  - Both reproductions pass without halting or deleting valid backups.
  - Run `cargo test -p cdk-federation --all-features -- aleph` and `cargo test -p cdk-axum --features federation -- aleph`.

---

## Part 3 — High-Severity On-Chain, Melt & Payment Observation Bugs

> **Context compaction gate:** Run `/compact` after Part 2 before starting Part 3; after completing and committing `R2-3-08`, pause and run `/compact` before starting Part 4.

---

### R2-3-01 (Review #6): Live On-Chain Observer Skips Any Deposit Whose Block Differs from `utxo.block` (Incomplete P1-02)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/payment_observation.rs:107-117, 947-969` (`confirmation_matches_known_anchor`, `observe_onchain_wallets_inner`)
- **Root Cause:** `observe_onchain_wallets_inner` skips any deposit whose confirmed block differs from `utxo.block` (both at `:955` and for `Reorged` at `:960-969`). Because `apply_reorg` keeps the orphaned `utxo.block`, honest observers permanently skip deposits re-mined in a new block after a reorg AND skip deposits where 1 Byzantine member reported a fake block hash first — completely defeating P1-02's `quorum_backed_field_set` in live nodes.
- **Reproduction Strategy:**
  - In `crates/cdk-federation/src/payment_observation.rs` tests (or `crates/cdk-axum/src/federation/tests/`): seed canonical `utxo` as (a) `Reorged` with `utxo.block = Some(BlockA)` while BDK wallet reports confirmed in `BlockB`, and (b) `Observed` with Byzantine `utxo.block = Some(FakeBlock)` while honest BDK wallet reports `RealBlock` -> run `observe_onchain_wallets_inner` -> confirm honest observer currently submits 0 deposit observations.
- **Cleanest Fix:**
  - Remove the `utxo.block == confirmation` filter in `observe_onchain_wallets_inner` for pre-liability (`!utxo.liability_issued`), `Quarantined`, and `Reorged` UTXOs (retaining only `confirmation.confirmation_depth >= utxo.minimum_confirmations` for `Reorged` recovery at `observation_epoch + 1`, and checking per-observer dedup against the current `observation_epoch` and exact `(block_hash, block_height, confirmation_depth)` so observers don't re-submit identical observations).
- **Verification:**
  - Honest observers submit their real block observation after reorg (recovering `Reorged -> Spendable`) and override a Byzantine first-liar block anchor.
  - Run `cargo test -p cdk-federation --all-features -- payment_observation`.

---

### R2-3-02 (Review #24): `chain_observation.rs` Pre-Liability Adoption Clears `conflicting_observers` While Keeping `Quarantined`, and Confirmation-Index Helpers Omit `txout`/`allocation` Check (Incomplete P1-02)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/chain_observation.rs:454-485, 864-874, 920-996, 1281-1286` (`quorum_backed_field_set`, `apply_deposit`, `validate_wallet_utxo`)
  - `crates/cdk-common/src/federation/chain_observation.rs:1318-1398` (`utxo_confirmed_operation_index`, `utxo_is_spendable_at_or_before`)
- **Root Cause:**
  1. `quorum_backed_field_set` adopts a new `(txout, allocation, block)` and clears `utxo.conflicting_observers` even when `confirmation_depth < minimum_confirmations`, while `repair_quarantine` requires `depth >= minimum_confirmations` — leaving `Quarantined` with empty `conflicting_observers`, which trips `validate_wallet_utxo`.
  2. `utxo_confirmed_operation_index` and `utxo_is_spendable_at_or_before` omit `observation.txout == utxo.txout && observation.allocation == utxo.allocation`, allowing retained minority Byzantine votes to corrupt confirmation indices.
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/chain_observation.rs` tests: (a) with `required_observers = 2, minimum_confirmations = 6`, apply M1 `(BlockA, depth 1)`, M2 `(BlockB, depth 1)` (quarantines), then M1 `(BlockB, depth 2)` -> confirm `apply_deposit` currently fails with `ChainObservationStateInvalid("quarantined UTXO has no conflicting observer")`; (b) apply Byzantine M1 `(fake_value, real_block, depth 6)` at op 10, M2 `(real_value, real_block, depth 6)` at op 15, M3 `(real_value, real_block, depth 6)` at op 16 -> confirm `utxo_confirmed_operation_index` currently returns `15` instead of `16`.
- **Cleanest Fix:**
  - When `utxo.state == Quarantined && !utxo.liability_issued && utxo.conflicting_observers.is_empty()` after pre-liability quorum adoption, transition `utxo.state` to `Spendable` if `matching_confirmed_observers() >= required_observers`, else `Observed` (preserving epoch-1 reorg recovery depth enforcement consistently).
  - Add `&& observation.txout == utxo.txout && observation.allocation == utxo.allocation` to both `utxo_confirmed_operation_index` and `utxo_is_spendable_at_or_before`.
- **Verification:**
  - Both reproductions pass cleanly with `utxo_confirmed_operation_index == 16` and valid pre-liability convergence.
  - Run `cargo test -p cdk-common --features federation,test -- chain_observation`.

---

### R2-3-03 (Review #7): Live Payment Observer Ignores All Subsequent Deposits/Payments on Reusable On-Chain & BOLT12 Mint Quotes Once `Paid | Issued`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/payment_observation.rs:738-742, 1226-1236, 1652-1654`
  - `crates/cdk/src/mint/federation/application.rs:348-351, 1192-1194` (`mint_quote_payments_are_final`, `probe_federation_mint_quote_payment`)
  - `crates/cdk-sql-common/src/mint/quotes.rs:1546-1564` (`get_federation_mint_quote_ids_for_payment_observation`)
  - `crates/cdk-common/src/federation/operation.rs:1248-1369, 1708-1713`
- **Root Cause:** Every live observation entry point short-circuits whenever `matches!(quote.state(), MintQuoteState::Paid | MintQuoteState::Issued)`, stranding 2nd on-chain deposits (while the FROST wallet spends the UTXO!) and 2nd BOLT12 payments; BOLT12 also hits replay-window `conflict_keys` collisions and `has_competing_quorums()` on sequential payments.
- **Reproduction Strategy:**
  - In `crates/cdk-federation/src/payment_observation.rs` (and `crates/cdk/src/mint/federation/tests/chain_observation.rs`): settle a 1st deposit on an on-chain mint quote (`state == Paid` / `Issued`), then confirm a 2nd UTXO deposit to the same address and invoke `submit_confirmed_mint_quote_payments` + `advance_one_mint_quote` -> confirm both currently skip the quote and leave `amount_paid` stuck at Deposit 1.
- **Cleanest Fix:**
  - Export/share `mint_quote_payments_are_final(&quote)` (`Bolt11 && Issued`) and use it consistently in `submit_confirmed_mint_quote_payments`, `classify_and_filter_active_quotes`, `advance_one_mint_quote`, `probe_federation_mint_quote_payment`, and `get_federation_mint_quote_ids_for_payment_observation` (SQL: include non-Bolt11 reusable quotes that are not expired/final).
  - For reusable BOLT12/Custom mint payment observations: include `amount_paid` / `payment_id` in `conflict_keys` and collapse per-observer to latest-accepted observation (or evaluate quorum per distinct `(payment_id, amount_paid)`) so a 2nd payment cleanly advances `amount_paid` without triggering `has_competing_quorums()`.
- **Verification:**
  - 2nd on-chain deposit and 2nd BOLT12 payment on already-`Paid`/`Issued` quotes are observed, finalized, and mintable.
  - Run `cargo test -p cdk-federation --all-features -- payment_observation` and `cargo test -p cdk --features "mint wallet federation" -- mint::federation`.

---

### R2-3-04 (Review #17): Melt Rollback (`Pending -> Unpaid | Failed`) Does Not Retire `Failed`/`Unpaid` Payment Observations (+ Non-Actor `Failed` Suppression)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:441-460, 1369-1377, 3350-3365, 4552-4658`
  - `crates/cdk-common/src/federation/operation.rs:1236-1369`
- **Root Cause:** `settle_paid_melt_quote` returns early on `Pending -> Unpaid | Failed` without retiring Attempt 1's `Failed`/`Unpaid` observations. On Attempt 2 of the same quote, stale Attempt 1 `Failed` observations either trigger immediate premature rollback (double-spend) or collide with Attempt 2's `Paid` quorum (`has_competing_quorums() == true`), deadlocking finalization forever. Additionally, `probe_federation_melt_quote_payment` (`:1369-1377`) suppresses non-actor `Failed`/`Unpaid` submissions, stalling failure rollbacks on idle `MemberQuorum` federations.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/melt.rs`: fail Attempt 1 of a melt quote via quorum `Failed` observations (rolling back `Pending -> Unpaid`), submit Attempt 2 (`Unpaid -> Pending`), then deliver quorum `Paid` observations -> confirm `has_competing_quorums()` currently deadlocks finalization (and a single late `Failed` observation prematurely rolls back Attempt 2).
- **Cleanest Fix:**
  - In `settle_paid_melt_quote` (`application.rs:451-460`): call `tx.retire_federation_payment_observations(FederationPaymentObservationContext::MeltQuote, &quote_id.to_string(), operation_index).await?` on `Pending -> Unpaid | Failed` rollbacks as well!
  - In `probe_federation_melt_quote_payment`: allow non-actor members to submit `Failed` / `Unpaid` observations when the payment backend authoritatively reports `Failed` (or once the lease actor has already observed `Failed`/`Unpaid` on that attempt) so `MemberQuorum` rollbacks complete promptly without waiting for unrelated journal traffic.
- **Verification:**
  - Retried melts finalize cleanly on `Paid` with zero premature rollback and zero `has_competing_quorums()` deadlock; failure rollbacks reach quorum promptly on idle federations.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::melt`.

---

### R2-3-05 (Review #18): Internal Melt Settlement Permits Partial/MPP Bolt11 Melts, Bricking Bolt11 Mint Quotes for 1 Sat
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/melt/shared.rs:1551-1607` (`settle_federation_internal_melt_in_transaction`)
  - `crates/cdk/src/mint/melt/melt_saga/mod.rs:706-740` (standalone parity check)
- **Root Cause:** `settle_federation_internal_melt_in_transaction` checks `mint_quote.amount > inputs_amount` instead of rejecting `MeltOptions::Mpp` and enforcing `locked_quote.amount() == mint_quote.amount` for Bolt11. A 1-sat MPP melt against a 100k-sat internal Bolt11 mint quote sets `mint_quote.amount_paid = 1 sat`, `state = Paid`, refunds 99,999 sats change, and permanently bricks the mint quote.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/melt.rs`: create a 1,000-sat Bolt11 mint quote and a 1-sat MPP melt quote referencing the same invoice, melt with 1,000 sat inputs + change -> confirm `settle_federation_internal_melt_in_transaction` currently succeeds, sets `amount_paid = 1`, and leaves the quote unmintable.
- **Cleanest Fix:**
  - Inside `settle_federation_internal_melt_in_transaction` (and standalone `attempt_internal_settlement`):
    1. Reject `matches!(locked_quote.options, Some(MeltOptions::Mpp { .. }))` with `Error::InternalMultiPartMeltQuote`.
    2. For Bolt11 mint quotes with `Some(expected_amount) = &mint_quote.amount`, require `total_spent == expected_amount.convert_to(net_inputs.unit())?` (returning definitive `Error::IncorrectQuoteAmount` otherwise).
- **Verification:**
  - Partial/MPP internal Bolt11 melt is definitively rejected without mutating the mint quote; full-amount internal melts continue to pass.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::melt` and `cargo test -p cdk --features "mint wallet" -- melt`.

---

### R2-3-06 (Review #19): Paid External Melts with `total_spent > amount + fee_reserve` (or Rounded Up via `convert_to_ceil`) Cannot Finalize
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/operation.rs:871-895` (`FederationMeltQuotePaymentObservation::validate_settlement`)
  - `crates/cdk/src/mint/federation/application.rs:1386-1395` (`probe_federation_melt_quote_payment`)
  - `crates/cdk/src/mint/melt/shared.rs:81-86, 1094-1111`
- **Root Cause:** `probe_federation_melt_quote_payment` sets `total_spent` using `convert_to_ceil`, which can exceed `amount + fee_reserve` (even by 1 msat rounded up, or on backends without strict fee caps), while `validate_settlement` rejects `total_spent > amount + fee_reserve`, preventing the paid melt from ever finalizing.
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/operation.rs` and `crates/cdk/src/mint/federation/tests/melt.rs`: construct a `Paid` `FederationMeltQuotePaymentObservation` with `amount = 100`, `fee_reserve = 5`, `total_spent = 106` (e.g., 105,001 msat rounded up to 106 sat) -> confirm `validate_settlement()` currently returns `Err(OperationStateInvalid)`.
- **Cleanest Fix:**
  - In `FederationMeltQuotePaymentObservation::validate_settlement`: require `total_spent >= self.amount` for `MeltQuoteState::Paid` (matching `finalize_melt_core_in_transaction`, which already safely caps returned change at 0 when `total_spent > net_inputs` and logs the overpaid fee), while still verifying `self.amount.checked_add(self.fee_reserve)` does not overflow. Verify all downstream melt-change calculations (`prepare_federation_melt_change`) use `saturating_sub` / zero-change handling cleanly when `total_spent > net_inputs`!
- **Verification:**
  - Over-reserve `Paid` observations pass validation, finalize the melt quote to `Paid`, spend inputs, and issue 0 change without halting.
  - Run `cargo test -p cdk-common --features federation,test` and `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::melt`.

---

### R2-3-07 (Review #29): `apply_federation_melt` Commits `Applied` Before Checking `verify_completed_federation_melt_operation` (Incomplete P2-02)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/application.rs:4833-4895` (`apply_federation_melt`)
  - `crates/cdk/src/mint/melt/shared.rs:1727-1759` (`execute_federation_melt_in_transaction`)
  - `crates/cdk/src/mint/melt/mod.rs:1427-1463`
- **Root Cause:** A post-replay-window duplicate `Melt` with a fresh `operation_id = op_2` for an already-`Paid` quote passes `check_terminal_paid_federation_melt_replay` (which ignores `operation_id`), commits `op_2` as `Applied` with a dangling `CompletedOperation` key, and then fails `verify_completed_federation_melt_operation(op_2)` (`Err(Internal)`), crashing batch apply when attempting to overwrite terminal `Applied` with `Failed`.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/melt.rs`: apply `Melt(Q)` under `op_1` to `Paid`, then apply a second `Melt(Q)` with identical inputs/outputs under `op_2` via `apply_federation_journal_entries_batch(..., true)` -> confirm it currently commits `op_2` as `Applied` and returns `Err(Internal)` / terminal-state overwrite error.
- **Cleanest Fix:**
  - Check `tx.get_completed_operation(&federation_operation_uuid(entry.operation_id)).await?` **inside** `execute_federation_melt_in_transaction` when `quote.state == MeltQuoteState::Paid`: only return idempotent `Ok(...)` if `op_id` itself owns the completed operation; otherwise return definitive `Error::RequestAlreadyPaid` before committing!
- **Verification:**
  - Duplicate post-window `Melt` under `op_2` cleanly records `Rejected(RequestAlreadyPaid)` without touching `CompletedOperation` or aborting batch apply; genuine same-`operation_id` replay remains idempotent.
  - Run `cargo test -p cdk --features "mint wallet federation" -- mint::federation::tests::melt`.

---

### R2-3-08 (Review #30): `cache_post_melt_custom` Unconditionally Caches Non-Terminal `Pending` / `Failed` Responses
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-axum/src/custom_handlers.rs:1430-1547, 1608-1656` (`process_federation_melt_request`, `federation_melt_quote_is_failed_terminal`, `cache_post_melt_custom`)
- **Root Cause:** `cache_post_melt_custom` unconditionally caches `Ok(result)` even when `result.state()` is `Pending` or `Failed`, returning stale `Pending, change: None` after settlement and blocking retries after rollback.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/custom_handlers/tests.rs`: execute `cache_post_melt_custom` on a federated melt that initially returns `Pending`, settle the quote to `Paid` with change signatures, then retry the identical `POST /v1/melt/...` -> confirm it currently returns the stale cached `Pending` response instead of `Paid` with change.
- **Cleanest Fix:**
  - Only call `mint_state.cache.set(cache_key, &result).await` in `cache_post_melt_custom` when `result.state() == MeltQuoteState::Paid` (never cache `Pending`, `Unknown`, `Unpaid`, or `Failed`), and treat `MeltQuoteState::Failed` consistently in `federation_melt_quote_is_failed_terminal`.
- **Verification:**
  - Retrying after settlement returns `Paid` with change signatures; retrying after rollback submits cleanly to consensus; terminal `Paid` responses remain NUT-19 cached.
  - Run `cargo test -p cdk-axum --features "federation federation-bdk federation-bark" -- custom_handlers`.

---

## Part 4 — Bark Failover/Recovery, FROST/DKG Hardening & Transport Liveness

> **Context compaction gate:** Run `/compact` after Part 3 before starting Part 4.

---

### R2-4-01 (Review #8): Bark `SigningAttemptAdvanced` Retries Permanently Fail on `IncomingClaim`, `LightningSend`, and `EmergencyExit` (Regression P1-01)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/runtime/incoming.rs:533, 671-703` (`execute_receive_claim`)
  - `crates/cdk-bark/src/runtime/outgoing.rs:248, 312-351` (`execute_lightning_send_htlcs`)
  - `crates/cdk-bark/src/runtime/maintenance.rs:732-785, 990` (`publish_emergency_exit`)
  - `crates/cdk-federation/src/frost_signing.rs:2772-2790, 2919-2926`
- **Root Cause:** Signers validate `trailer.session_id` using `authorization_attempt` (`>= 2` after `SigningAttemptAdvanced`), but `execute_receive_claim`, `execute_lightning_send_htlcs`, and `publish_emergency_exit` keep `custody_attempt = plan.attempt` (`1`), causing every retry to fail with `FrostSigningInvalid` in an infinite retry loop.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs` (and `crates/cdk-axum/src/federation/tests/`): advance `SigningAttemptAdvanced(attempt = 2)` on `IncomingClaim`, `LightningSend`, and `EmergencyExit` and run the custody signing step against honest signers -> confirm all 3 currently fail with session-ID attempt mismatch.
- **Cleanest Fix:**
  - Propagate `custody_attempt.attempt` into `claim.custody_attempt` (`incoming.rs`), `bark_plan.custody_attempt` (`maintenance.rs`), and `LightningSend` execution session (`outgoing.rs`, checking `bark/src/federation.rs` to ensure `send_matches_plan` / `execute_lightning_send_htlcs` uses the active `custody_attempt` cleanly just like `execute_lightning_send_revocation` does!).
- **Verification:**
  - All 3 paths succeed cleanly on `attempt = 2` after a simulated attempt-1 signer outage.
  - Run `cargo test -p cdk-bark --features federation-bark` and `cargo test -p cdk-axum --features "federation federation-bark" -- bark`.

---

### R2-4-02 (Review #14): Follower `post_bark_receive_secret` Allows Overwriting Consensus-Accepted Receive Secret -> Permanent `ProjectionInvalid` Halt (Regression P3-08)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/secret_store.rs:714-741, 897-923` (`persist_before_ack`, `can_rebind_unaccepted_locator`)
  - `crates/cdk-axum/src/federation/bark_secret_routes.rs:21-56` (`post_bark_receive_secret`)
  - `crates/cdk-bark/src/recovery_driver.rs:130-162` (`reconcile_from`)
- **Root Cause:** Followers leave `record.accepted = None` until `reconcile_from` runs, and `post_bark_receive_secret` never checks consensus before allowing P3-08's locator re-bind. A Byzantine actor (or retry race) can commit `ReceiveIntent(K)` + `ReceivePrepared(K)` and send `post_bark_receive_secret(K + 1)` to followers, overwriting `binding` to `K + 1` and causing `reconcile_from` to fail permanently with `ReceiveSecretConflict` / `ProjectionInvalid`.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs` (or `crates/cdk-axum/src/federation/tests/`): prepare `ReceiveIntent(K)` on a follower, commit `ReceiveIntent(K)` + `ReceivePrepared(K)` in consensus, send `post_bark_receive_secret(K + 1)` to the follower before `reconcile_from`, then run `reconcile_from` -> confirm the follower hits `ReceiveSecretConflict` / `ProjectionInvalid`.
- **Cleanest Fix:**
  - In `post_bark_receive_secret`: check `state.mint.federation_bark_action(request.binding.action_id)` — if the action already exists in consensus with a different binding/destination, reject the re-bind immediately!
  - In `secret_store.rs`: when re-binding an unaccepted record (P3-08), also verify in `mark_intent_accepted` that `record.binding` matches the accepted intent (and retain or safely check prior unaccepted bindings by `(action_id, record_hash)` so a late-arriving consensus acceptance of `K` after an honest re-bind to `K + 1` STILL resolves the preimage cleanly without `ReceiveSecretConflict`!).
- **Verification:**
  - Both Byzantine post-commit re-bind and honest race between `K` and `K + 1` reconcile cleanly without `ProjectionInvalid`, while P3-08's locator-collision retry continues to pass.
  - Run `cargo test -p cdk-bark --features federation-bark` and `cargo test -p cdk-axum --features "federation federation-bark" -- bark`.

---

### R2-4-03 (Review #27): Bark `select_recovery_step`, `reconcile_maintenance`, and Actor Failover Mismatches Deadlock Recovery & Payments
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-bark/src/recovery_driver.rs:421-511, 637-678` (`reconcile_maintenance`, `select_recovery_step`)
  - `crates/cdk-bark/src/node/incoming.rs:388-394, 499-521, 575`
  - `crates/cdk-bark/src/node/outgoing.rs:271, 668` and `runtime/outgoing.rs:320, 760`
  - `crates/cdk/src/mint/federation/projection.rs:634-646, 1306, 1573`
  - `crates/cdk-federation-bark/src/validation.rs:395`
- **Root Cause:**
  1. `select_recovery_step` matches `action.phase == SigningAttemptAdvanced` without checking `effective_phase()`, returning `None` and halting all VTXO refreshes/exits whenever any payment action is in `SigningAttemptAdvanced`; `reconcile_maintenance` dispatches on `action.phase` instead of `effective_phase()`.
  2. After `ReceiveIntent -> ReceivePrepared` standby failover, `action.actor` becomes the standby member while `node/incoming.rs` still uses `intent.actor`, causing `projection.rs:636` to permanently reject `IncomingClaim`.
  3. After `SigningAttemptAdvanced` rotates `action.actor` on payment actions, downstream consensus/runtime checks still require `plan.actor` while FROST signers require `action.actor`.
- **Reproduction Strategy:**
  - In `crates/cdk-bark/src/tests.rs`: (a) place a `LightningSend` in `SigningAttemptAdvanced` alongside a due refresh / `ExitPlanned` -> confirm `select_recovery_step` returns `None`; (b) failover `ReceivePrepared` to Member 2 (`action.actor = M2`, `intent.actor = M1`) -> confirm `IncomingClaim` plan uses `M1` and is rejected by consensus; (c) rotate `action.actor` via `SigningAttemptAdvanced` on `LightningSend` / `IncomingClaim` / `FailedSendRevocation` -> confirm standby actor is blocked by `plan.actor` checks.
- **Cleanest Fix:**
  - Filter/dispatch on `action.effective_phase()` in `select_recovery_step` and `reconcile_maintenance`.
  - Use `action.actor` consistently in `node/incoming.rs:388-394, 499-521, 575`, `node/outgoing.rs:271, 668`, `runtime/outgoing.rs:320, 760`, `validation.rs:395`, and `projection.rs:1306, 1573` (matching `validate_maintenance_transition_header` and `validate_receive_claim_transition_header`).
- **Verification:**
  - All 3 failover/recovery reproductions pass cleanly.
  - Run `cargo test -p cdk-bark --features federation-bark`, `cargo test -p cdk-federation-bark`, and `cargo test -p cdk --features "mint wallet federation federation-bark"`.

---

### R2-4-04 (Review #31): `validate_bark_recovery_package_set` Does Not Bind `package.parent` to `plan.artifacts`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk/src/mint/federation/projection.rs:2029-2120` (`validate_bark_recovery_package_set`)
- **Root Cause:** `validate_bark_recovery_package_set` validates CPFP change allocations and recovery inputs, but never verifies that each `package.parent` matches a P2A exit transaction committed in `plan.artifacts`.
- **Reproduction Strategy:**
  - In `crates/cdk/src/mint/federation/tests/`: submit an `ExitRegistered` transition whose `package.parent` is a fabricated P2A transaction not present in `plan.artifacts` -> confirm `validate_bark_recovery_package_set` currently accepts it.
- **Cleanest Fix:**
  - Extract the exact set of P2A exit parent transactions from `plan.artifacts` (`FederationBarkArtifactKind::Transaction`) and verify `package_set.packages` matches them 1-to-1 (rejecting unknown, duplicate, or missing exit parents).
- **Verification:**
  - Fabricated P2A parent tx is rejected; legitimate `ExitRegistered` packages continue to pass.
  - Run `cargo test -p cdk --features "mint wallet federation federation-bark" -- mint::federation` and `cargo test -p cdk-bark --features federation-bark`.

---

### R2-4-05 (Review #23): Missing Caller Authorization on On-Chain FROST Signing and Bark Recovery Endpoints (1-of-N Nonce-Burn DoS)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/frost_signing.rs:2084-2287, 2631-2723, 3365-3492, 3563-3718`
- **Root Cause:** Unlike `validate_bark_authorization` (`:2793`), on-chain FROST signing (`validate_cdk_authorization`, `validate_cdk_batch_authorization`) and Bark recovery (`validate_bark_recovery`) ignore `caller`. Any single non-coordinator Byzantine member can call `commit` + `abort` (or send a malformed `sign`) every 30-second lease to burn honest signers' nonces and permanently deadlock all on-chain withdrawals, RBF bumps, and emergency exit CPFP packages.
- **Reproduction Strategy:**
  - In `crates/cdk-axum/src/federation/tests/frost_signing.rs`: have a non-coordinator member (not `plan.coordinator`) send `commit_batch` / `abort_batch` for the current active attempt -> confirm honest signers currently accept it and burn the attempt's nonces, blocking the honest coordinator.
- **Cleanest Fix:**
  - Pass `caller` into `validate_cdk_authorization`, `validate_cdk_batch_authorization`, and `validate_bark_recovery`:
    - For Bark recovery: require `caller == Some(action.actor)` (matching `validate_bark_authorization`).
    - For on-chain FROST: enforce `caller == Some(plan.coordinator)` for `commit`/`sign`/`abort` (and check whether fallback aggregators exist after `signing_aggregator_grace` — if so, allow active `plan.signer_set` members only after grace and strictly disallow non-coordinator members from invoking `abort` before grace; check all existing `frost_signing` tests for how `caller` is populated!).
- **Verification:**
  - Non-coordinator `commit`/`sign`/`abort` requests are rejected without creating or burning nonces; legitimate coordinator signing and failover still pass.
  - Run `cargo test -p cdk-axum --features "federation federation-bdk federation-bark" -- frost_signing` and `cargo test -p cdk-federation --all-features -- frost_signing`.

---

### R2-4-06 (Review #25): `sequence as i64` in `set_federation_dkg_member_sequence` Bricks Member Startup & Bypasses Monotonicity (Gap in P3-11)
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-sql-common/src/mint/federation/journal.rs:2266-2288, 3724-3751`
  - `crates/cdk-common/src/federation/transport.rs` (`FederationSignedRequest::verify`)
  - `crates/cdk-federation/src/bootstrap.rs:323`
- **Root Cause:** `FederationSignedRequest::verify` accepts `sequence > i64::MAX`, and `set_federation_dkg_member_sequence` binds `sequence as i64` (negative integer). On restart, `get_federation_dkg_member_sequences` (`column_as_number! -> u64`) fails permanently with `InvalidConversion`, or `ON CONFLICT ... WHERE last_sequence < EXCLUDED.last_sequence` evaluates `FALSE` and fails to persist the watermark.
- **Reproduction Strategy:**
  - In `crates/cdk-sqlite` / `crates/cdk-common/src/federation/transport.rs`: call `set_federation_dkg_member_sequence(M1, u64::MAX)` followed by `get_federation_dkg_member_sequences()` -> confirm it fails with `InvalidConversion` (and after setting `100`, setting `u64::MAX` leaves `100` unchanged).
- **Cleanest Fix:**
  - Reject `self.sequence > i64::MAX as u64` (or `self.sequence == 0`) in `FederationSignedRequest::verify` (returning `FederationError::RestStaleSequence` / `RestSignatureInvalid` or a structured invalid-sequence error) AND replace `sequence as i64` in `set_federation_dkg_member_sequence` with `i64::try_from(sequence).map_err(|_| database::Error::InvalidValue)?` so no negative value can ever be written to SQL.
- **Verification:**
  - Sequences `> i64::MAX` are rejected at both transport verification and DB persistence layers; valid sequences up to `i64::MAX` persist and reload cleanly.
  - Run `cargo test -p cdk-common --features federation,test -- transport` and `cargo test -p cdk-sqlite --features federation-bark`.

---

### R2-4-07 (Review #32): `FederationFrostDkgRound2Request::decode_package` Omits Inner `package.sender() == self.sender` Check
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-common/src/federation/frost_dkg.rs:259-281` (`FederationFrostDkgRound2Request::decode_package`)
  - `crates/cdk-axum/src/federation/dkg_routes.rs:298-355`
- **Root Cause:** Unlike Round 1 (`frost_dkg.rs:124`), Round 2's `decode_package` omits `package.sender() != frost_member(self.sender)?`, allowing a Byzantine peer to persist a Round 2 package sealed with mismatched AAD sender that fails AEAD decryption on every DKG driver tick.
- **Reproduction Strategy:**
  - In `crates/cdk-common/src/federation/frost_dkg.rs` tests: wrap Member 3's valid `DkgRound2Package` inside a `FederationFrostDkgRound2Request` with `self.sender = Member 2` and call `decode_package` -> confirm it currently returns `Ok(...)`.
- **Cleanest Fix:**
  - Add `|| package.sender() != frost_member(self.sender)?` to `FederationFrostDkgRound2Request::decode_package` (matching Round 1 at `:124`).
- **Verification:**
  - Mismatched inner sender is rejected before sealing/persistence; all DKG tests pass.
  - Run `cargo test -p cdk-common --features federation,test -- frost_dkg` and `cargo test -p cdk-axum --features federation -- dkg`.

---

### R2-4-08 (Review #26): Lost-Wakeup Race in `FederationOperationNotifications::register_waiter` / `wait`
- **Status:** `[x] Reproduced` `[x] Fixed` `[x] Verified` `[x] Committed`
- **Locations:**
  - `crates/cdk-federation/src/state.rs:636-720` (`FederationOperationWaiter::wait`, `notify`, `register_waiter`)
  - `crates/cdk-federation/src/operation_pipeline.rs:733, 829, 860, 894, 1048, 1068, 1138, 1178`
- **Root Cause:** `register_waiter` calls `notifier.notify.clone().notified_owned()` without pinning and calling `.enable()` before releasing the mutex, and `wait()` awaits `notified` without checking `waiter_response`. When `notify()` runs between `register_waiter` and `waiter.wait().await`, `notify_waiters()` fires into an un-enabled waiter and is permanently lost.
- **Reproduction Strategy:**
  - In `crates/cdk-federation/src/state.rs` unit tests: call `register_waiter(op_id, 16)` (receiving `Waiting(waiter)`), call `notifications.notify(response, 16)` **before** polling `waiter.wait()`, then `tokio::time::timeout(Duration::from_millis(200), waiter.wait()).await` -> confirm it currently times out!
- **Cleanest Fix:**
  - Replace `tokio::sync::Notify` in `OperationNotifier` with `tokio::sync::watch::Sender<Option<FederationSubmitOperationResponse>>` (or store a `Pin<Box<OwnedNotified>>` and call `notified.as_mut().enable()` **while holding `self.inner`** inside `register_waiter`, plus check `waiter_response` before awaiting in `wait()`). `tokio::sync::watch` is even cleaner because a `watch::Receiver` can never miss a state transition regardless of poll timing!
- **Verification:**
  - Deterministic lost-wakeup test resolves immediately with `response` (zero hang, zero leaked waiter count).
  - Run `cargo test -p cdk-federation --all-features -- state` and `cargo test -p cdk-axum --features federation -- operation_results`.

---

## Final Campaign Sign-Off Checks (After Part 4)

- [x] `RUST_MIN_STACK=16777216 cargo test -p cashu`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-common --features federation,test`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk --features "mint wallet federation federation-bark"`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-federation --all-features`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-bark --features federation-bark`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-frost && RUST_MIN_STACK=16777216 cargo test -p cdk-frost-bip32 -p cdk-frost-bark --features cdk-bdk/esplora`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-axum --features "federation federation-bdk federation-bark iroh"`
- [x] `RUST_MIN_STACK=16777216 cargo test -p cdk-sqlite --features federation-bark`
- [x] Local 5-member deployment smokes: `just fed-regtest`, `just fed-regtest-cli-smoke`, `just fed-regtest-cli-smoke-slow-member`
- [x] Standalone isolation check: `python3 scripts/check_standalone_api.py`
- [x] Format & lint: `cargo fmt --all -- --check` and `cargo clippy --all-targets -- -D warnings` across all federation-related crates
