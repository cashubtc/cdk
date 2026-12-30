# Changelog

<!-- All notable changes to this project will be documented in this file. -->
<!-- The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), -->
<!-- and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html). -->


## [Unreleased]

### Added

- cdk/cdk-mintd: Select the keyset version for new keysets explicitly with `MintBuilder::with_keyset_version` or the mintd `keyset_version` setting (`CDK_MINTD_KEYSET_VERSION`), which takes precedence over `use_keyset_v2`.

### Changed

- cdk: **BREAKING** - `KeysetRotation::use_keyset_v2: bool` is replaced by `keyset_id_type: KeySetVersion`.
- cdk-mintd: **BREAKING** - `Info::from_env` now returns `Result<Info, config::ConfigError>` to report invalid keyset version overrides.
- cdk-common: **BREAKING** - `MakePaymentResponse` gained optional `bolt12_payer_proof_inputs`. Downstream `MintPayment` backends that construct the struct with a literal must set the field, or use `MakePaymentResponse::new(...)` which leaves it unset.

### Fixed

- cdk-mintd: Reject invalid `CDK_MINTD_KEYSET_VERSION` values during configuration loading instead of falling back to another keyset version selector.
- cdk-mintd: Fake-wallet `keyset_rotations` reject unknown `version` values instead of silently creating a V1 keyset.
- cashu: P2BK V4 tokens now encode `pe` as CBOR bytes. Wallets using CDK 0.16–0.18 must upgrade to receive these tokens. Updated wallets continue to accept legacy hex-encoded tokens (#2712).

### Removed

- cdk-common/cdk/cdk-ffi: **BREAKING** - Remove the shared `wallet::Wallet` trait and its forwarding implementations. Use concrete wallet methods instead; see the [v0.19 migration guide](docs/migrations/v0.19.md#wallet-trait-removal). The exported UniFFI API is unchanged.

## [0.18.9](https://github.com/cashubtc/cdk/releases/tag/v0.18.9)

### Summary

Version 0.18.9 trims native binding binaries, preserves host applications’ logging settings, and restores the default secp256k1 tables for desktop and server builds.

### Changed

- cdk-ffi: Reduces binding size by trimming dependencies and optimizing release profiles, linking, and SQLite builds. The bindings retain bundled SQLite on iOS 14 and 16 KiB page alignment on Android (#3201, #3202) ([thesimplekid]).

### Fixed

- cdk-ffi: Initializing logging now preserves an existing tracing subscriber installed by the host application (#3206) ([thesimplekid]).
- cdk-mintd, cdk-cli: Release builds no longer inherit the Swift bindings’ secp256k1 `lowmemory` feature. Android, iOS, and published Swift packages still use the smaller tables ([thesimplekid]).
- cdk-bdk: Enables Tokio’s test utilities for standalone Esplora tests so they can run independently of the rest of the workspace ([thesimplekid]).

## [0.18.8](https://github.com/cashubtc/cdk/releases/tag/v0.18.8)

### Summary

Version 0.18.8 limits the work a WebSocket client can cause on the mint: incoming messages are capped in size, repeated subscription filters are deduplicated, and subscription backfill is bounded and stops when the client goes away. It also updates the LDK crates to 0.2.9.

### Added

- cdk-common: `Subscriber::is_closed` and `Subscriber::closed` report when the subscription has been cancelled or its channel closed, so backfill work can stop early ([thesimplekid]).

### Changed

- cdk-ldk-node: Updates `ldk-node` to 0.7.1, `lightning` to 0.2.9, `lightning-invoice` to 0.34.9, `lightning-types` to 0.3.9, `lightning-liquidity` to 0.2.9, and `lightning-persister` and `lightning-transaction-sync` to 0.2.8 (#3128) ([thesimplekid]).

### Fixed

- cdk-axum: WebSocket messages and frames larger than 512 KiB are rejected and the connection is closed. Requests are parsed without building an intermediate `serde_json::Value` or copying the incoming text frame ([thesimplekid]).
- cdk-common: Repeated filters in a subscription request are deduplicated, keeping their original order; invalid filters are still rejected ([thesimplekid]).
- cdk: Subscription backfill stops when the client unsubscribes or disconnects, apart from payment checks already in flight, and the mint runs at most 32 backfills concurrently ([thesimplekid]).

## [0.18.7](https://github.com/cashubtc/cdk/releases/tag/v0.18.7)

### Summary

Version 0.18.7 validates the amount of BOLT12 invoices fetched by the CLN backend.

### Fixed

- cdk-cln: A BOLT12 invoice returned by `fetchinvoice` must match the requested amount; a melt whose invoice amount differs fails with `Bolt12InvoiceAmountMismatch` ([thesimplekid]).

## [0.18.6](https://github.com/cashubtc/cdk/releases/tag/v0.18.6)

### Summary

Version 0.18.6 raises the minimum `serde_json` version to 1.0.157.

### Changed

- workspace: Requires `serde_json` 1.0.157 or later and updates the stable, MSRV, and fuzz lockfiles to match ([thesimplekid]).

## [0.18.5](https://github.com/cashubtc/cdk/releases/tag/v0.18.5)

### Summary

Version 0.18.5 fixes wallet restore overwriting the state of proofs the wallet already holds, which could make reserved or pending proofs spendable again. The wallet also verifies keysets against their IDs when loading mint metadata.

### Fixed

- cdk: `restore` inserts only proofs the wallet does not already have, preserving the state and operation ownership of stored proofs; previously an unclaimed sent token or a prepared send became spendable again after a restore. Pending proofs not owned by an operation are released when the mint reports them unspent. Restore totals still count every proof found, including those already stored (#2813) ([amartya1523]).
- cdk: The wallet selects the requested keyset by ID and verifies its keys against the mint's metadata, including when loading cached keys. It refetches invalid cached keysets and rejects conflicting keys for the same ID ([thesimplekid]).

## [0.18.4](https://github.com/cashubtc/cdk/releases/tag/v0.18.4)

### Summary

Version 0.18.4 fixes HTLC refund spending, rejects duplicate spending condition tags and ambiguous short keyset IDs, and corrects wallet handling of melt change after a keyset rotation and of repeated proofs on receive. It also fixes `cdk-mintd` builds that enable BDK without CLN or LND.

### Fixed

- cashu: Short keyset IDs resolve only when they match a single full V2 keyset ID, as required by NUT-00; ambiguous matches return `AmbiguousShortKeysetId` instead of the first match. Full IDs and repeated metadata for the same keyset still resolve (#2861) ([thesimplekid]).
- cashu: Spending conditions that repeat a `locktime`, `pubkeys`, `refund`, `sigflag`, `n_sigs`, or `n_sigs_refund` tag are rejected with `DuplicateTag` instead of using the first occurrence (#2888) ([robwoodgate]).
- cashu: Expired HTLCs can be refunded with a signature-only witness that carries no preimage (#2641) ([Arthur031221]).
- cashu: HTLC verification falls back to the refund path when the receiver path fails, so an expired HTLC can be spent with refund signatures, or as anyone-can-spend, even when the witness also carries a valid preimage (#2894) ([amartya1523]).
- cdk: Melt change is unblinded with the keyset the blank outputs were created for rather than the keyset active at finalization, so change remains usable when the keyset rotates during a melt (#2753) ([robwoodgate]).
- cdk: `receive_proofs` rejects repeated proofs before the receive saga starts, so nothing is reserved or recorded for a request the mint would reject (#2867) ([lorenzolfm]).
- cdk-mintd: Builds with the `bdk` feature but without `cln` or `lnd` compile again; the shared fee defaults are available to the BDK backend (#2846, #3020) ([thesimplekid]).

## [0.18.3](https://github.com/cashubtc/cdk/releases/tag/v0.18.3)

### Summary

Version 0.18.3 fixes FFI runtime teardown panics, hardens SQL transaction cleanup, and prevents lost SQLite in-memory databases from being silently replaced with empty databases.

### Fixed

- cdk-ffi: Dropping an owned Tokio runtime from an async context no longer panics during binding teardown. Drops from synchronous contexts retain graceful blocking shutdown (#2731).
- cdk-sql-common/cdk-sqlite: Transaction cleanup retains ownership of pooled connections until the transaction has ended and discards connections when cleanup fails, is cancelled, or times out. SQLite skips rollback when no transaction is active, preserving healthy connections (#2769).
- cdk-sqlite: Losing an in-memory database connection now causes subsequent operations to return a database error instead of silently opening a fresh, empty database (#2769) ([thesimplekid]).

## [0.18.2](https://github.com/cashubtc/cdk/releases/tag/v0.18.2)

### Summary

Version 0.18.2 adds seed-based recovery of signing keys for known mint quotes and fixes persisted wallet quote state, LND payment validation and rounding, and legacy mint configuration imports. It also updates dependencies and improves BDK signing and receive logging.
Operators upgrading from v0.17 must still follow the [v0.18 migration guide](docs/migrations/v0.18.md).

### Compatibility Notes

- cdk/cdk-common: **BREAKING for custom wallet trait implementations** - The `Wallet` trait requires `fetch_mint_quote_with_key_search`; downstream implementations must add this method ([thesimplekid]).
- cdk-mintd/cashu: Historical Nutshell BIP32 keysets with IDs containing an explicit zero expiry can be imported while preserving their original IDs and signing keys. This does not change wallet verification: CDK wallets still reject these noncanonical legacy IDs. Preserve the original raw seed and derivation paths when importing; see the migration guide for details ([thesimplekid]).

### Added

- cdk/cdk-ffi: `fetch_mint_quote_with_key_search` recovers a known quote's NUT-20 signing key from the original wallet seed within a caller-specified search limit. Matching keys are stored and the derivation counter advances past the recovered index; existing keys are preserved, NpubCash quotes are skipped, and unsuccessful searches can be retried with a larger limit. Plain `fetch_mint_quote` does not search ([thesimplekid]).
- cashu: `derive_quote_locking_keys` derives a range of NUT-20 quote keys from a shared parent ([thesimplekid]).
- cdk-cli: `mint --quote-id` fetches the quote and searches for its signing key with `--key-search-limit` (default 1,000), allowing restored wallets to claim unissued funds using a known quote ID and the original seed. A `restore-mint-quote` SDK example documents the same workflow ([thesimplekid]).

### Changed

- workspace: Refreshed stable and MSRV dependency lockfiles, including security fixes, and raised the rust-lightning requirement to 0.2.7 ([thesimplekid]).
- cdk-bdk: Requires BDK wallet 3.2 and uses caller-owned signers for both external and change inputs, reconstructing both signers when reloading the wallet ([thesimplekid]).

### Fixed

- cdk: Mint and melt quote status checks return persisted database state, including current versions, ownership, accounting, and retained payment proofs. Recovery reloads quotes before applying updates so stale snapshots do not overwrite recovery changes (#2639) ([asmo]/[thesimplekid]).
- cdk: Mint quote fetches and status checks reject mismatched response quote IDs. Batch status checks validate response counts and ordered IDs before updating any local quote ([asmo]/[thesimplekid]).
- cdk-cli: Minting failures propagate to the caller when claiming quotes ([thesimplekid]).
- cdk-lnd: Amountless BOLT11 quotes and payments require a positive amount; explicit amounts must match fixed-amount invoices, and dispatch lets LND read fixed amounts from the invoice (#2660) ([thesimplekid]).
- cdk-lnd: MPP payments require an invoice total and a positive shard no larger than that total, with checked amount and fee-limit conversions. Route-query failures before the first send return an authoritative failure; failures after a send remain ambiguous for recovery (#2661) ([thesimplekid]).
- cdk-lnd: Sat-denominated BOLT11 quotes round the millisatoshi principal up for fixed, MPP, and amountless payments ([thesimplekid]).
- cdk-bdk: Ignored receive outputs are logged at TRACE instead of DEBUG, reducing noise during repeated scans ([thesimplekid]).
- cdk-mintd: Existing-mint imports accept legacy metadata pubkeys unrelated to the signing seed. Embedded signers are verified against recorded historical keysets; remote signers are checked against historical IDs, including issuance and redemption records, with a stored-pubkey fallback when no history exists. Later configuration updates and startup continue to enforce the saved signer fingerprint ([thesimplekid]).
- cashu/cdk-mintd: Historical Nutshell keyset verification is explicitly scoped to imports, preserving canonical keyset generation and normal verification. Legacy import tests also supply the required SQLCipher password ([thesimplekid]).
- ci: Publishing an older stable release no longer replaces the `mintd:latest` Docker manifests; only the release matching GitHub's latest release updates them (#2562, #2577) ([thesimplekid]).

## [0.18.1](https://github.com/cashubtc/cdk/releases/tag/v0.18.1)

### Summary

Version 0.18.1 improves wallet signature validation and recovery, payment-backend reliability, and PostgreSQL TLS enforcement.
It also restores compatibility with existing mints using shorter legacy seeds, adds more detailed payment lifecycle logging, and restores the `armeabi-v7a` and `x86` Android targets in binding releases.
Operators upgrading from v0.17 must still follow the [v0.18 migration guide](docs/migrations/v0.18.md).

### Added

- cdk/cdk-mintd: Structured payment lifecycle logs include quote and saga transitions, incoming payments, issuance totals, melt fee and change outcomes, and the age and idle time of incomplete melt sagas (#2509) ([thesimplekid]).

### Changed

- workspace: Refreshed the stable and MSRV dependency lockfiles ([thesimplekid]).

### Fixed

- cdk: Receive and restore responses validate signature counts, requested amounts and keysets, and supplied DLEQ proofs before storing spendable proofs, while preserving optional DLEQ support and zero-amount placeholders during seed restore (#2547) ([thesimplekid]/[asmo]).
- cdk: Swap, issuance, and receive recovery retain pending state until every expected output is restored. Empty, partial, duplicate, unknown, or mismatched responses no longer discard recovery state; optional melt change still supports partial recovery (#2548) ([thesimplekid]).
- cdk: Mint recovery limits backend payment-status checks to ten seconds and defers stalled operations without releasing reserved proofs ([thesimplekid]).
- cdk/cdk-cln/cdk-ldk-node: Sat-denominated BOLT11 and BOLT12 quote principals round up, payment totals round principal plus actual fees up once, and recovery preserves native-unit status checks. Paid responses with unexpected units retain recovery state instead of releasing input proofs (#2537) ([thesimplekid]).
- cdk-cln: Payment event streams reconnect with backoff after RPC failures and resume from the persisted payment index (#2514) ([thesimplekid]).
- cdk-ldk-node: Existing BOLT12 dispatch claims resolve through outgoing payment status, with amounts converted to the requested unit. Other claim errors propagate instead of reporting a terminal failure while a payment may still settle (#2529) ([thesimplekid]).
- cdk-ldk-node: Replayed paid BOLT12 payments round combined principal and fees up once when converting millisatoshis to satoshis, matching the initial payment path and avoiding excess change ([thesimplekid]).
- cdk-lnd: Already-expired invoices fail before payment dispatch, preventing melts from remaining pending when LND never creates a payment; existing paid or pending results are preserved (#2497) ([thesimplekid]).
- cdk-lnd: Replayed paid and pending BOLT11 payments return totals in the requested unit, rounding fractional satoshis up. Already-paid sat quotes no longer fail with `UnitMismatch`, including when the invoice has since expired ([thesimplekid]).
- cdk-bdk: Replayed outgoing payments return their durable paid or pending state before validation and fee estimation, including when no spendable UTXOs remain, and convert stored amounts to the requested unit (#2523) ([thesimplekid]).
- cdk-bdk: Bitcoin Core synchronization handles replacement blocks below the previous tip, retries staged wallet writes before reconciliation, and moves bounded block fetching and transaction broadcasting off async workers. Cancellation stops further block fetching (#2526) ([thesimplekid]).
- cdk-bdk: Esplora requests use a ten-second timeout, zero request concurrency is rejected, and chain backends skip missed polling ticks to avoid catch-up bursts after slow synchronization (#2527) ([thesimplekid]).
- cdk-axum: NUT-29 batch issuance and status routes reject oversized batches and duplicate quote IDs before per-quote database lookups; status requests also respect the configured issuance limit (#2536) ([thesimplekid]).
- cdk-sql-common: Keyset fees update in a consistent keyset-ID order to avoid deadlocks between concurrent completed operations (#2542) ([thesimplekid]).
- cdk-postgres/cdk-mintd: PostgreSQL TLS modes enforce the requested negotiation and certificate verification policy, preserve connection-string settings when no explicit mode is supplied, and reject invalid modes or connector errors. Primary and authentication database settings are validated without connecting (#2553) ([thesimplekid]).
- cdk-mintd: Startup compares effective PostgreSQL TLS policies, accepting equivalent stored and bootstrap settings while rejecting invalid modes and conflicting policies ([thesimplekid]).
- cdk-mintd: Malformed management RPC enablement and management RPC/signatory insecure-transport environment overrides resolve to false, including non-Unicode values, while preserving override precedence (#2553) ([thesimplekid]).
- cdk-mintd: Existing-mint imports, configuration validation and updates, and restarts accept nonempty legacy seeds shorter than 32 bytes. The minimum applies only to new mints using local signing material; remote signatories skip local seed-length checks (#2501) ([thesimplekid]/[asmo]).
- cdk-mintd: The logging subscriber honors the most verbose configured output, making configured TRACE logging available (#2509) ([thesimplekid]).
- bindings: Android releases again include `armeabi-v7a` and `x86` native libraries alongside the 64-bit targets (Evan Kaloudis).
- bindings: FFI release recipes run workflows from the requested release tag, and release-tag checks use the upstream repository (#2494) ([thesimplekid]).

## [0.18.0](https://github.com/cashubtc/cdk/releases/tag/v0.18.0)

### Summary

Version 0.18.0 moves `cdk-mintd` to a database-authoritative configuration model and adds an explicit configuration lifecycle for validating, importing, applying, exporting, and rolling back mint settings. Keeping configuration with the mint's primary database gives every replica one validated source of truth and avoids drift between local files and environment overrides. Mint operators **must migrate and initialize their v0.17 configuration before starting v0.18**; follow the [v0.18 migration guide](docs/migrations/v0.18.md) for preparation, migration, verification, and rollback instructions.

This release also adds NUT-16 animated QR tokens, deterministic NUT-12 DLEQ nonces and NUT-20 quote keys, NUT-25 BOLT12 offer descriptions, persistent wallet request pacing, and resumable batch minting. Durable melt coordination and broader input and secret handling improve reliability and security.

Key highlights include:
- **Required Mint Configuration Migration**: Existing operators must import their effective v0.17 TOML and environment configuration into the mint database before startup and explicitly select new-mint or existing-mint initialization.
- **Database Migrations**: Mint and wallet databases gain quote timestamps, transaction states, canonical saga transaction IDs, and deterministic derivation counters.
- **Wallet Reliability**: Request pacing, atomic proof reservations and wallet creation, transaction lifecycle tracking, resumable batch minting, and stronger saga recovery reduce ambiguous or partially persisted state.
- **Protocol and Interoperability**: NUT-12 deterministic nonces, NUT-16 animated QR tokens, richer NUT-18 payment constraints, and NUT-25 BOLT12 offer descriptions improve interoperability.
- **Mint Operations**: Durable melt coordination improves multi-instance operation, and management RPCs are split into focused services.
- **Security Hardening**: Untrusted protocol fields are bounded, and secret-bearing output is redacted.

### Breaking Changes and Migrations

> [!WARNING]
> Mint operators must stop the mint and back up the complete database and working directory before migrating to v0.18 or restoring an existing mint. Once v0.18 opens and migrates the database, returning to an earlier release may require restoring the pre-upgrade backup.

- cdk-mintd: **BREAKING — REQUIRED MINT OPERATOR ACTION** - Configuration is now stored authoritatively in the primary mint database. Normal startup no longer reads `config.toml` or applies operational `CDK_MINTD_*` overrides. Before the first v0.18 start, stop the mint, back up its database and working directory, then run `cdk-mintd config migrate`, `config validate`, and `config init` as documented in the [v0.18 migration guide](docs/migrations/v0.18.md). `config init` requires exactly one of `--new-mint` or `--existing-mint`, and Docker initialization requires `CDK_MINTD_INIT_MODE`. Downgrading after v0.18 touches the database may require restoring that backup (#2242) ([asmo]).

    ```bash
    cdk-mintd config migrate --file /path/to/legacy-config.toml --output /path/to/migrated-config.toml
    cdk-mintd config validate --file /path/to/migrated-config.toml
    cdk-mintd config init --existing-mint --file /path/to/migrated-config.toml
    cdk-mintd
    ```

- cdk-mintd: **BREAKING** - Lightning-specific configuration names are generalized to payment backends: `[ln]`/`[[ln]]` become `[payment_backend]`/`[[payment_backend]]`, `ln_backend` becomes `backend`, `CDK_MINTD_LN_*` becomes `CDK_MINTD_PAYMENT_BACKEND_*`, and `CDK_PAYMENT_PROCESSOR_LN_BACKEND` becomes `CDK_PAYMENT_PROCESSOR_BACKEND`. The migration command translates released v0.17 names automatically (#2354) ([asmo]).
- cdk-mintd: **BREAKING** - Remote signatory settings move from `[info]` into `[signatory]`; plaintext management RPC and gRPC payment-processor connections now require an explicit `allow_insecure = true`. The migration command preserves released v0.17 behavior while making insecure operation explicit (#2141, #2138) ([prusnak]).
- database: **DATABASE MIGRATION** - SQLite and PostgreSQL mint databases add `mint_quote.updated_at` and a keyset epoch used for coordinated rotations. Wallet SQLite/PostgreSQL databases add transaction status and proof derivation indices, re-key saga-managed transactions to canonical saga IDs, add deterministic derivation counters, and drop the unused `mint_quote.created_time` column. Equivalent Supabase and Redb migrations are applied where applicable. These migrations run when databases are opened; back up first and do not assume an older binary can safely open the migrated database (#2119, #2267, #2273, #2321, #2319) ([thesimplekid]/[asmo]/[crodas]/[vnprc]).
- cdk: **BREAKING** - Wallet keyset APIs are consolidated around `keysets()`, `active_keyset()`, `keyset()`, and `set_keysets()`; the older load, fetch, refresh, and filtered keyset methods are removed from `Wallet` and `WalletTrait` (#2096) ([crodas]).
- cdk: **BREAKING** - `WalletTrait` implementations must provide the `CrossMintTransferQuote` associated type and `cross_mint_transfer_quote_max()` (#2266) ([thesimplekid]).
- cdk-common: **BREAKING** - `MintKeysDatabase` replaces autocommit keyset reads with epoch and transaction-scoped keyset operations for multi-instance signatories (#2273) ([crodas]).
- cashu: **BREAKING** - Mint and melt quote response structs require a `method` field, and `MeltQuoteBolt12Response` is now distinct from `MeltQuoteBolt11Response` (#2178) ([asmo]/[thesimplekid]).
- cashu: **BREAKING** - `BlindSignature::new()` and `MintRequest::sign()` now borrow `&SecretKey` instead of taking ownership (#2187) ([thesimplekid]).
- cashu/cdk: **BREAKING** - The generic NUT-17 notification payload deserialization surface is replaced by raw JSON plus kind-aware decoding after the subscription kind is known; `WsResponseResult` is now the shared subscribe/unsubscribe acknowledgement struct (#2198, #2348) ([thesimplekid]).
- cdk-bdk/cdk-ldk-node: **BREAKING** - Public `ChainSource` APIs add Electrum variants, exhaustive matches and struct literals must be updated, and Esplora configurations must provide an explicit URL (#2227) ([thesimplekid]).
- cdk-http-client: **BREAKING** - `RequestBuilderExt` is removed; its fluent request methods are inherent on the selected request builder (#1608) ([lescuer97]/[thesimplekid]).
- cdk-common: **BREAKING** - `payment::Error::Lightning` is renamed to `payment::Error::Backend`, and public mint/payment-backend configuration types use payment-backend rather than LN-specific names (#2354) ([asmo]).
- cdk/cdk-ffi: **BREAKING** - Atomic `pay_request` methods are replaced by a prepared payment-request flow. Callers must inspect the resolved method and fees, then explicitly confirm or cancel the reserved payment. Delivery failures retain the pending operation ID so an unclaimed send can be revoked instead of paid again.
- cdk-nostr: **BREAKING** - The standalone `cdk-npubcash` and `cdk-nwc` crates are consolidated into feature-gated `cdk-nostr` modules, with shared key handling, NIP-44 encryption, and restartable NIP-17 inbox support.
- cashu/cdk-common: **BREAKING** - `PreMint` and `ProofInfo` gain an optional `derivation_index` field, so downstream Rust struct literals must initialize it.
- cashu: **BREAKING** - Mint private-key containers (`MintKeys`, `MintKeyPair`, and `MintKeySet`) no longer implement `Serialize`, preventing accidental export of mint signing keys.

### Added

- cashu: NUT-16 animated QR token encoding and fountain-fragment decoding, with matching FFI types and fuzz coverage (#2265) ([thesimplekid]).
- cashu: Deterministic NUT-12 DLEQ nonce derivation with protocol test-vector coverage (#2122) ([thesimplekid]).
- cdk: Deterministic NUT-20 quote signing keys backed by persistent per-wallet derivation counters (#2321) ([thesimplekid]).
- cdk: Persistent token-bucket request pacing shared by mint origin and destination host, with builder, trait, and FFI configuration plus an explicit shutdown flush API (#2251, #2324, #2334, #2336, #2357) ([crodas]).
- cdk: Maximum-balance Lightning transfer planning and CLI support for fixed or full-balance cross-mint transfers (#2266) ([thesimplekid]).
- cdk: Wallet transaction lifecycle states (`pending`, `completed`, and `failed`) across database backends and FFI (#2267) ([asmo]).
- cashu/cdk: NUT-18 payment requests support method-specific fees, preferred mints, strict mint constraints, and corresponding wallet/CLI routing (#2007) ([d4rp4t]/[thesimplekid]).
- cdk-http-client: Bitreq as the lightweight default native HTTP backend, additive backend features, preconfigured/stateful transports, a WebSocket stream adapter, and stable transport DNS hooks (#1608, #2230) ([lescuer97]/[prusnak]/[thesimplekid]).
- cdk-bdk/cdk-ldk-node: Electrum chain-source support for synchronization, broadcast, and fee estimation (#2227) ([thesimplekid]).
- cdk-signatory: In-memory key serving, keyset subscription refresh, transactional derivation allocation, and opt-in active/active keyset sharing across instances (#2225, #2270, #2273) ([crodas]).
- cdk-mint-rpc: New `KeysetService` and `QuoteService` management APIs, served alongside the legacy `CdkMint` service; the quote service uses typed states and returns effective TTLs (#2239, #2294) ([orangeshyguy21]).
- cdk-payment-processor: Custom mint quote RPCs propagate the quote ID, public key, and optional amount (#2146, #2295) ([asmo]/[Dario]).
- cdk-ffi: `mint_unissued_quotes` is exposed to language bindings (#2201) ([j-kon]).
- cashu: Mint and melt settings expose their supported payment method names (#2120) ([thesimplekid]).
- cashu/cdk/cdk-common/cdk-ffi: Mints can advertise NUT-25 BOLT12 offer-description support, wallets validate the capability before requesting descriptions, and payment backends and RPCs propagate the setting end to end.
- cdk: Unissued mint quotes can be grouped by mint and keyset and minted in batches, with per-quote saga progress persisted for restart-safe recovery.
- cdk-nostr/cdk-ffi: Npub.cash support can synchronize and reconcile locked quotes, claim only quotes created through npub.cash, and expose the workflow through the CLI and FFI.
- cdk-common/cdk-postgres: Transaction-scoped PostgreSQL advisory locks and partitioned connection pools support safe payment dispatch and recovery across mint replicas.
- cdk-common: Database transactions support atomic conditional key-value writes for concurrent ownership transitions.
- cdk-mint-rpc: Payment-method management APIs are available through the management RPC and CLI.
- cashu/cdk: Mint information advertises the enforced maximum request-array length, and spending witnesses use typed representations instead of raw strings.
- cdk/cdk-common/cdk-ffi: Wallets persist NUT-13 derivation indices across supported database backends, expose them through FFI `ProofInfo`, and prefer spending unindexed and older deterministic proofs when otherwise equivalent.

### Changed

- cdk-mintd: Added `config migrate`, `validate`, `init`, `show`, `apply`, `export`, and `rollback` commands, secret `env:`/`file:` references, signer identity validation, staged configuration activation, and one-generation rollback. Existing-mint initialization, configuration apply, and ordinary restarts fail closed when a configured BDK wallet database is missing, uninitialized, or does not match the configured mnemonic and network; intentional wallet creation requires one-shot `--allow-new-bdk-wallet` permission (#2242) ([asmo]).
- cdk: Mint quote accounting follows NUT-04 counters with `amount_paid`, `amount_issued`, and `updated_at`; wallets ignore stale quote responses that would move accounting backwards (#2119) ([thesimplekid]).
- cdk: Wallet keyset access returns complete keysets, supports explicit manual keysets, and gracefully falls back to cached metadata when refresh fails (#2096) ([crodas]).
- cdk: Proof reservation is all-or-nothing and repository wallet creation is atomic per mint and unit (#2290, #2291) ([crodas]).
- cdk: Custom currency units are normalized to lowercase (#2269) ([thesimplekid]).
- cdk-http-client: Retriable HTTP requests use backoff, response size and redirect handling are hardened, BIP-353 DNS resolution uses the configured transport, and Tor WebSocket/auth/OIDC traffic stays on the configured transport (#1608, #2200, #2230, #2287) ([thesimplekid]/[prusnak]/[crodas]).
- cdk-mint-rpc: The CLI quote-state command is renamed to `update-mint-quote-state` with the old spelling retained as an alias (#2294) ([orangeshyguy21]).
- cdk-ldk-node: BOLT12 quote-to-payment lookup mappings are persisted for restart recovery (#2320) ([thesimplekid]).
- cdk-mintd: Startup configuration is strictly validated, unknown fields and unsupported backends fail early, and environment/file precedence is materialized by the migration flow (#1962, #2242) ([asmo]).
- cdk-cli: `mint-info` can query configured wallets without requiring a mint URL; terminal output escapes control characters (#1958, #2305) ([TheMhv]/[thesimplekid]).
- cdk: NUT-18 payment-request preparation exposes method and input fees, preserves advertised transport order, and requires explicit confirmation before payment.
- cdk-mint: Melt dispatch no longer holds database connections across payment-backend network calls, while durable quote coordination and saga states prevent concurrent replicas from dispatching or recovering the same melt and drive polling, backend-event, and startup reconciliation.
- cdk-mint-rpc: Mint-quote state overrides, including marking a quote paid without backend confirmation, are disabled by default and require an explicit configuration or environment opt-in.
- workspace: Unused dependencies were removed, small dependencies were replaced by standard-library or in-tree equivalents, arithmetic paths use checked operations, and the stable and MSRV lockfiles were refreshed.
- security: Secret keys, proof secrets, credentials, chain URLs, transaction spans, FFI diagnostics, signed P2PK metadata, and other sensitive values are redacted or stripped from logs and debug output. Untrusted terminal and log text is escaped, and unsafe migration filenames are rejected (#2305) ([thesimplekid]).

### Fixed

- cdk-axum: Batch mint quote status and custom melt quote routes reject quote IDs whose payment method does not match the requested route (#2108, #2163) ([prusnak]/[thesimplekid]).
- cdk: Wallet melt cancellation and recovery recheck quote state before releasing proofs, preserve melt metadata, and release only the proofs owned by the cancelled operation (#2135, #2137, #2171) ([asmo]).
- cdk: Ambiguous mint failures preserve proofs for recovery, offline sends cannot silently perform swaps, and NUT-20/29 signed-quote recovery retains its legacy fallback (#2176, #2308) ([asmo]/[thesimplekid]).
- cdk: NUT-19 replay is constrained and WebSocket reconnects classify failures and back off instead of spinning (#2272) ([prusnak]).
- cdk: Wallet mint public keys now round-trip using their stored binary encoding and invalid stored keys return errors instead of being treated as absent (#2318, #2360) ([vnprc]/[thesimplekid]).
- cdk: Mint saga acquisition, recovery, concurrent database writes, and melt finalization use consistent ordering to avoid duplicate ownership and PostgreSQL deadlocks (#2328) ([thesimplekid]).
- cdk: Auth wallet creation respects mint support, and auth, OIDC, Tor WebSocket, and BIP-353 requests use the configured transport to avoid proxy bypasses (#1608, #2200) ([thesimplekid]/[lescuer97]).
- cdk-bdk: On-chain fee estimation returns checked errors instead of overflowing, and new Bitcoin Core wallets avoid unnecessary genesis scans (#2116, #2271) ([thesimplekid]).
- cdk-sqlite: SQLCipher keys use parameterized `pragma_update`, so quotes and SQL metacharacters in passphrases are handled safely (#2099) ([kcres001]).
- cdk: Mint keyset refresh tasks are awaited during shutdown, and signatory subscriptions refresh rotated keysets after reconnects (#2225) ([crodas]).
- cdk: NUT-17 streams survive malformed or unsupported nested notifications and correlate shared acknowledgements by JSON-RPC request ID (#2348) ([thesimplekid]).
- cdk-payment-processor: Optional custom quote amounts are preserved over gRPC (#2146) ([asmo]).
- cashu/cdk-axum/cdk-mint: NUT-17 subscription IDs, custom kinds, filters, custom payment-method names, and custom melt request fields are length-bounded before they reach persistent or pub/sub state.
- cdk-mint: Duplicate proof Ys no longer lose their existing proof state.
- cdk: Extreme mint-controlled amounts return `AmountOverflow` instead of panicking.
- cdk-mint: Stale or contradictory payment status cannot roll back an indeterminate melt dispatch.
- cdk-cln/cdk-ldk-node: BOLT12 quote bindings and dispatch claims are write-once, preventing retries or concurrent calls from redirecting recovery or paying multiple invoices. CLN also respects configurations that disable BOLT12.
- cdk-bdk: Receive addresses cannot be reassigned across quotes, and send-intent quote IDs are reserved atomically under concurrent use.
- cashu: Spending-condition construction rejects duplicate P2PK keys, wallet-only locking helpers are feature-gated correctly, and NUT-18 request casing is preserved in BIP-321 URIs.
- cdk-mintd: Default configuration paths are resolved lazily, environment-only authorization policy is preserved, invalid LND fee percentages are rejected, exported configuration files are owner-only on Unix, and gRPC payment-processor clients use secure transport settings.
- regtest/bindings: Regtest startup, payment-state checks, seed isolation, path handling, and Kotlin native-library stripping are more reliable.

### Removed

- cdk-lnbits: Removed first-class LNbits backend support after its announced final support in v0.17; LNbits integrations can move to an external payment processor ([thesimplekid]).
- cdk: Removed the superseded wallet keyset load/fetch/refresh APIs (#2096) ([crodas]).
- cdk-http-client: Removed the public `RequestBuilderExt` import requirement (#1608) ([thesimplekid]).

## [0.17.7](https://github.com/cashubtc/cdk/releases/tag/v0.17.7)

### Fixed

- cdk: Limit payment status checks during mint recovery to ten seconds, deferring timed-out sagas without releasing reserved proofs ([thesimplekid]).
- cdk-lnd: Reject expired Bolt11 invoices before payment dispatch as definitive failures, while preserving existing paid or pending payment results ([thesimplekid]).
- cdk-integration-tests: Correct fake-wallet tests to keep proofs pending for uncertain payment outcomes, use definitive failures for refund checks, and bound uncertain-payment cases to prevent hangs ([thesimplekid]).
- release: Run FFI release workflows from the release tag so backport releases use their matching workflow definitions ([thesimplekid]).
- release: Check for release tags on the upstream remote before publishing crates ([thesimplekid]).

## [0.17.6](https://github.com/cashubtc/cdk/releases/tag/v0.17.6)

### Added

- cdk-mint-rpc: Add operator deposit address generation to the management RPC and CLI ([thesimplekid]).
- cdk-mint-rpc: Expose transaction output quote details and input outpoints in BDK wallet transaction results ([thesimplekid]).

### Changed

- ci: Enable fallback for all Nix commands ([thesimplekid]).

### Fixed

- cdk-lnd: Classify validation and no-route errors before payment dispatch as authoritative failures ([thesimplekid]).
- cdk-ldk-node: Wake payment waiters from terminal LDK events instead of polling ([thesimplekid]).

## [0.17.5](https://github.com/cashubtc/cdk/releases/tag/v0.17.5)

### Added

- cdk-mint-rpc: Add BDK wallet balance, transaction history, and address balance queries to the management RPC and CLI ([thesimplekid]).

### Fixed

- cdk: Keep quote status updates and melt settlement state consistent ([thesimplekid]).
- cdk: Improve blind auth proof handling ([thesimplekid]).
- cdk: Normalize payment backend error responses ([thesimplekid]).
- cdk-bdk: Support millisatoshi-denominated melts when creating on-chain sends ([thesimplekid]).

## [0.17.4](https://github.com/cashubtc/cdk/releases/tag/v0.17.4)

### Added

- cdk-cln: Use CLN `xpay` for outgoing Bolt11 and Bolt12 payments ([thesimplekid]).

### Changed

- cdk, cdk-ffi: Restore wallet repository units from persisted mint metadata without contacting configured mints during startup ([asmo]).

### Fixed

- cdk: Allow LNURL-pay invoice description hash mismatches while retaining strict invoice amount validation ([thesimplekid]).
- cdk: Refresh mint quote snapshots after signing-key resolution to prevent optimistic-lock conflicts during single and batch minting ([thesimplekid]).
- cdk: Migrate legacy npubcash signing keys only for provenance-confirmed quotes while preserving external keys and existing quote metadata ([thesimplekid]).

## [0.17.3](https://github.com/cashubtc/cdk/releases/tag/v0.17.3)

### Added

- cdk, cdk-nwc, cdk-ffi: NIP-47 wallet service support with an NWC service crate, wallet integration, FFI bindings, example usage, and E2E coverage ([asmo]).
- cdk-ffi: Waitable async on-chain melt confirmation APIs and live async melt coverage ([thesimplekid]).
- ci: macOS 26 static build support ([asmo]).

### Changed

- cdk: Payment event streams now terminate more explicitly after final payment states ([thesimplekid]).

### Fixed

- cashu: Accept unknown fields in NUT-30 on-chain quote responses ([thesimplekid]).
- cashu: Decode NUT-17 notification payloads according to the subscription kind ([thesimplekid]).
- cdk: Record recovered melt transactions during wallet saga recovery ([thesimplekid]).
- cdk: Remove finalized swap sagas during mint recovery cleanup ([thesimplekid]).
- cdk: Return null expiry values for no-expiry Bolt12 mint quotes ([thesimplekid]).
- cdk-ffi: Preserve prepared melt metadata across FFI conversions ([thesimplekid]).

## [0.17.2](https://github.com/cashubtc/cdk/releases/tag/v0.17.2)

### Added

- cdk-ffi: Expose NUT-27 mint backup through wallet repository bindings ([thesimplekid]).

### Fixed

- cdk-cln, cdk-ldk-node: Prioritize payment hash status checks when resolving Lightning payment status ([thesimplekid]).
- kotlin: Support Android 16 KB page sizes, use the Android JNA artifact for `cdk-android`, ship compatible Android JNA and x86 libraries, and parse Android ELF alignment exponents ([thesimplekid]).
- swift: Add framework bundle metadata to Swift release artifacts ([thesimplekid]).

## [0.17.1](https://github.com/cashubtc/cdk/releases/tag/v0.17.1)

### Fixed

- cdk: Token handling now decodes proofs from inactive keysets when redeeming or inspecting tokens ([thesimplekid]).
- cdk: Issue saga recovery treats mint input and output limit errors as definitive failures instead of falling back to restore ([thesimplekid]).
- cdk-cln: Persist CLN Bolt12 quote lookup IDs before payment so pending payments can be checked after restart ([thesimplekid]).
- cdk-ldk-node: Release reserved proofs when pending LDK payments fail during melt recovery ([thesimplekid]).

## [0.17.0](https://github.com/cashubtc/cdk/releases/tag/v0.17.0)

### Summary

Version 0.17.0 introduces **NUT-30 on-chain payment support** and a new **BDK-backed on-chain payment backend**. This release expands mint operation with multiple payment backends per currency unit, Redis Cluster cache support, seed-file startup, and new management RPC fields. Wallet flows gain stronger payment request routing, P2PK signing key support, token-based melt preparation, configurable Nostr restore options, and broader saga recovery hardening.

Key highlights include:
- **NUT-30 On-chain Payments**: Protocol types and wallet/mint support for on-chain mint and melt flows.
- **BDK Backend**: New `cdk-bdk` crate with Bitcoin Core RPC and Esplora chain-source support, fee tiers, confirmation tracking, and regtest wiring.
- **Mint Backend Flexibility**: `cdk-mintd` can configure multiple payment backends per currency unit and load seeds from a file.
- **LNbits Deprecation Notice**: Version 0.17.0 is the final CDK release that supports the LNbits backend.
- **Language Binding Releases**: Kotlin JVM, Go, Dart, and Swift binding release workflows were added or improved.
- **Security Hardening**: Additional validation for tokens, NUT-26 TLVs, P2PK/refund conditions, CATs, DLEQ proofs, proxy setup, LNURL callbacks, and Lightning address metadata.
- **Recovery and Reliability**: Wallet and mint saga recovery, async melt finalization, WebSocket cleanup, SQL migrations, and Lightning backend accounting were hardened.

### Added
- cashu: NUT-30 on-chain payment method types for mint and melt quotes, fee options, selected fee indexes, and quote state notifications ([thesimplekid]).
- cdk: On-chain mint and melt support across wallet, mint, HTTP client, subscriptions, and integration tests ([thesimplekid]).
- cdk-bdk: New BDK payment backend with Bitcoin Core RPC and Esplora chain sources, BIP84 wallet derivation, fee estimation, batching scaffolding, and recovery handling ([thesimplekid]).
- cdk-mintd: BDK backend configuration, on-chain regtest wiring, backend limits, and seed-file startup support ([thesimplekid]/[asmo]).
- cdk-mintd: Multiple Lightning payment backends per currency unit ([asmo]).
- cdk-axum: Redis Cluster support for the cache backend ([GEET3001]).
- cdk: `Wallet::prepare_melt_token()` to prepare melts from encoded tokens directly ([Forte11Cuba]).
- cdk: `RestoreOptions` for tuning Nostr wallet restore behavior ([Forte11Cuba]).
- cdk: P2PK signing key support for wallet sends and persisted wallet keys ([vnprc]).
- cdk: `mints` field support when creating NUT-18 payment requests ([a1denvalu3]).
- cdk: Generic async payment events and `QuoteId` identifiers for payment backends ([thesimplekid]).
- cdk: `load_from_db` support for `MintMetadataCache` ([crodas]).
- cdk-fake-wallet: Custom payment method support and on-chain test support ([thesimplekid]).
- cdk-mint-rpc: `tos_url` in `GetInfoResponse` and `UpdateTosUrl` management RPC support ([crodas]).
- cdk-ffi: Kotlin JVM bindings and publication pipeline (#1797) ([crodas]).
- cdk-ffi: Go bindings, Dart publish workflow with prebuilt binary support, Swift CI-built XCFramework release flow, and unified FFI binding release workflows ([crodas]).
- fuzz: Additional fuzz targets for token conversion, keyset derivation, DLEQ, P2PK, HTLC, short keyset IDs, and structured Cashu types ([thesimplekid]).

### Changed
- cdk-supabase: **BREAKING** - Wallet encryption keys are now derived with scrypt and tracked with migration metadata ([thesimplekid]/[asmo]).
- cdk: On-chain melt fee selection now uses explicit `fee_index` values and exposes multiple fee options per quote ([thesimplekid]).
- cdk: Quote IDs use UUID v7 for better database locality ([thesimplekid]).
- cdk: `payment_preimage` fields were renamed to `payment_proof` in wallet and mint quote storage ([thesimplekid]).
- cdk-common: `wait_invoice` payment backend APIs were renamed to `payment_event_stream` and use event-driven payment handling ([thesimplekid]).
- cdk: Mint and melt quote handling now uses polymorphic quote enums for method-specific behavior ([thesimplekid]).
- cdk: Locked-proof send handling now uses an explicit send mode instead of a passthrough boolean ([thesimplekid]).
- cdk: Keyset expiry is enforced for mint operations ([gudnuf]).
- cdk-cln: CLN backend amount handling now uses millisatoshis ([thesimplekid]).
- cdk-lnbits: LNbits dependency and v1 integration paths were updated; this is the final release that supports the LNbits backend ([thesimplekid]).
- cdk-prometheus: Metrics accounting and in-flight metric handling were reworked ([thesimplekid]/[asmo]).
- ci: Release and binding workflows were hardened, moved to newer Node actions, and gained pre-release handling ([thesimplekid]/[crodas]).

### Fixed
- cashu: Reject duplicate NUT-01 amount keys, duplicate token proof secrets, duplicate NUT-26 NUT-10 fields, and oversized NUT-26 TLV lengths ([thesimplekid]).
- cashu: Token decoding and byte-slice parsing now fail safely instead of panicking on invalid input ([thesimplekid]).
- cdk: Reject CATs without client binding, DLEQ tokens from other mints, invalid refund tags, zero-signature spending conditions, and signature amount mismatches in sagas ([thesimplekid]).
- cdk: Validate custom payment method paths, LNURL callback invoices, Lightning address components and metadata, and DNSSEC behavior outside Tor ([thesimplekid]).
- cdk: Auth keyset handling now enforces auth-only keysets, preserves wildcard endpoint matching, returns active auth keyset pubkeys, and keeps auth metadata cache TTLs ([thesimplekid]).
- cdk: Wallet builder seeds are zeroized on drop and npubcash quotes no longer persist wallet seed bytes ([thesimplekid]).
- cdk: Wallet saga recovery now handles async melt finalization, failed melt confirms, send rollback, pending-spent proofs, fast-path swap recovery, and confirmed send cancellation correctly ([thesimplekid]).
- cdk: Wallet proof reservation for sends and pending melt transaction proofs is scoped more narrowly to avoid locking unrelated proofs ([thesimplekid]).
- cdk: Payment requests without a unit now default to sat and payment request mint filtering is applied when selecting wallets ([thesimplekid]).
- cdk: Mint LND melt spend accounting, blind-auth expiry checks, quote signature ordering, paid melt quote change ordering, and batch mint quote subscription snapshots were corrected ([thesimplekid]/[a1denvalu3]).
- cdk: Split amounts must be non-zero and coin selection with locked proofs was corrected ([thesimplekid]).
- cdk-ldk-node: Bolt12 mint and melt handling, outgoing routing-fee accounting, pending payment resolution, and incoming offer lookup were stabilized ([thesimplekid]).
- cdk-ldk-node: Dashboard amount conversions were checked, CSRF/dashboard hardening was added, and Docker binding defaults to localhost ([thesimplekid]).
- cdk-lnd: Mint quote TTL is honored on invoices and no-route MPP errors are surfaced ([thesimplekid]).
- cdk-axum: WebSocket connection and subscription limits are enforced, unsubscribe cleanup cancels background tasks, notification decoding respects subscription kind, and cache growth is bounded ([thesimplekid]).
- cdk-mintd: Multi-unit environment variables, multiple keyset rotations, backend support checks, CLN bare-tilde RPC paths, and management RPC env vars were fixed ([thesimplekid]).
- cdk-cli: Balance output is scoped by unit, npubcash mint selection is pinned, and idle timeout behavior was fixed ([thesimplekid]).
- cdk-ffi: FFI conversions now surface errors instead of panicking, mint info conversion errors propagate, placeholder key values were removed, and runtime handling was consolidated ([thesimplekid]/[crodas]).
- cdk-sql-common: Vector binds bypass cached statements, empty `IN` clause guards are centralized, melt quote indexes and migrations were repaired, and blind signature order indexes were added ([thesimplekid]/[crodas]/[Forte11Cuba]).
- cdk-postgres: Failed setup connections are marked stale and PostgreSQL config debug output is redacted ([thesimplekid]).
- cdk-redb: Keyset counter overflow is rejected ([thesimplekid]).
- cdk-supabase: RPC function names are encoded and wallet persistence tests/migrations were hardened ([thesimplekid]/[asmo]).
- cdk-payment-processor: Mint quote IDs are propagated to payment backends ([Dario]).
- cdk-prometheus: Metric wrappers and in-flight metric accounting were corrected ([thesimplekid]/[asmo]).

### Removed
- cdk-axum: Removed Swagger/OpenAPI support ([thesimplekid]).
- cdk: Removed duplicate exported types now provided by shared crates ([thesimplekid]).
- dev: Removed the dead Greenlight command path ([thesimplekid]).

## [0.16.0](https://github.com/cashubtc/cdk/releases/tag/v0.16.0)

### Summary

Version 0.16.0 introduces **NUT-28 (Pay-to-Blinded-Key)** and **NUT-29 (Batch Minting)** as significant protocol enhancements. This release also brings **BIP-321 (Bitcoin Payment Requests)** support and **BIP-353** resolution in the CLI. A major architectural refinement introduces the `WalletTrait`, unifying core and FFI wallet implementations.

Key highlights include:
- **NUT-28 (Pay-to-Blinded-Key)**: Privacy-enhancing P2PK variant that blinds keys before spending.
- **NUT-29 (Batch Minting)**: Support for batching mint quotes for improved efficiency.
- **BIP-321 Support**: Complete parsing and creation of Bitcoin payment requests (BIP-321).
- **WalletTrait**: Unified abstraction for all wallet types, simplifying integrations and FFI bindings.
- **Improved WASM Support**: Refactored WebSocket client and time handling for better browser compatibility.
- **CLI Enhancements**: BIP-353 resolution, NUT-26 PR support, and improved mint management commands.

### Added
- cdk: NUT-29 Batch Minting support (#1698) ([thesimplekid]).
- cdk: NUT-28 Pay-to-Blinded-Key (P2BK) support (#1253, #1729) ([lollerfirst]).
- cdk: BIP-321 (Bitcoin Payment Requests) parsing and creation (#1716) ([thesimplekid]).
- cdk: `WalletTrait` shared between core and FFI wallets for improved architectural consistency (#1581) ([crodas]).
- cdk: WASM-compatible WebSocket client abstraction (#1615) ([crodas]).
- cdk: Added `inactive/expired` keysets to `MintBuilder` ([crodas]).
- cdk: Added `config_unit` to `MintBuilder` (#1659) ([thesimplekid]).
- cdk: Added `get_mint_quotes` to the mint database trait (#1689) ([thesimplekid]).
- cdk: Added MacOS builds to the automated release process (#1702) ([thesimplekid]).
- cdk: Subscribe to mint quote state changes in FFI bindings (#1725) ([Forte11Cuba]).
- cdk: Add `to_bech32_string` to FFI (#1712) ([thesimplekid]).
- cdk: Store Nostr payment request information (#1732) ([thesimplekid]).
- cdk: Add keys and mint info to mock connector for testing (#1727) ([thesimplekid]).
- cdk: Add keyset methods to `WalletTrait` and FFI (#1789) ([crodas]).
- cdk: Add Supabase wallet database backend (#1540) ([asmogo]).
- cdk-cli: BIP-353 human-readable address resolution (#1739) ([thesimplekid]).
- cdk-cli: NUT-26 Payment Request CLI subcommands (#1731) ([thesimplekid]).
- cdk-cli: Recover from incomplete saga command (#1674) ([thesimplekid]).
- cdk-mintd: Home page and footer with custodial information (#1760, #1771) ([thesimplekid]).
- cdk-mintd: Add `expose_private_channels` configuration for CLN backend (#1758) ([4xvgal]).

### Changed
- cdk: **BREAKING** - Unified `melt` and `melt_async` logic in the mint implementation (#1715) ([0xEgao]).
- cdk: **BREAKING** - NUT-18 payment requests now use `Vec<T>` instead of `Option<Vec<T>>` for better consistency (#1664) ([Forte11Cuba]).
- cdk: Upgraded `redb` to version 3.0.0 (#1672) ([thesimplekid]).
- cdk: Align signatory keyset derivation with the remote signer specification (#1257) ([lescuer97]).
- cdk: For mint quotes, use enum for mint connector selection (#1708) ([thesimplekid]).
- cdk: Replaced `TryFrom<MeltQuote>` with a direct `OutgoingPaymentOptions` function for cleaner API (#1724) ([TheMhv]).
- cdk: Use amount with unit in gRPC communication (#1616) ([thesimplekid]).
- cdk: Remove default features of `hyper-rustls` to reduce binary size and dependencies (#1768) ([thesimplekid]).
- cdk: Static release builds for all platforms (#1683) ([thesimplekid]).
- cdk: Tor service default configuration (#1449) ([gandlafbtc]).
- cdk: Inject version header at client level instead of per request (#1766) ([Forte11Cuba]).
- cdk: Moved spending conditions implementation to `nut10` module for better organization (#1714) ([TheMhv]).

### Fixed
- cdk: Auth token (NUT-22) no longer requires base64 padding for better compatibility (#1755) ([crodas]).
- cdk: Wallet restore now scans all keysets, including inactive ones, to prevent missed funds (#1753) ([crodas]).
- cdk: Correctly filter sagas and quotes by wallet unit and mint URL (#1759) ([thesimplekid]).
- cdk: Ensure `extra_json` is persisted on `mint_quotes` in SQL backends (#1742) ([vnprc]).
- cdk: Publish pubsub notifications only after successful transaction commit ([thesimplekid]).
- cdk: Allow denomination reuse in amount split for restricted keysets (#1676) ([thesimplekid]).
- cdk: Compensate for failed sagas in the mint to ensure consistency (#1675) ([thesimplekid]).
- cdk: Fixed saga proof reservation in the wallet to prevent accidental spending during pending operations (#1728) ([thesimplekid]).
- cdk: Pass currency unit through protobuf instead of hardcoding Msat in `MakePayment` (#1673) ([crodas]).
- cdk: Fixed wallet validation for impossible multisig and refund configurations (#1711) ([ritoban23]).
- cdk: Handle WASM compatibility in WebSocket client and time handling (#1615, #1662) ([crodas]).
- cashu: Accept first tag in spending condition if multiple are provided (#1805) ([thesimplekid]).
- cdk-axum: CORS preflight now allows all headers instead of hardcoded list (#1798) ([robwoodgate]).
- cdk-mint-rpc: Added missing version header to all mint RPC CLI subcommands (#1764) ([thesimplekid]).

### Removed
- cdk: Remove `output_already_signed` (#1690) ([thesimplekid]).
- cdk: Remove redundant unit field from `get_payment_quote` (#1704) ([thesimplekid]).
- cdk: Remove deprecated `promises` field from `RestoreResponse` (#1663) ([Forte11Cuba]).

## [0.15.1](https://github.com/cashubtc/cdk/releases/tag/v0.15.1)

## Fixed

- cdk: Add limits to secret and witness ([thesimplekid])
- cdk: build_with_seed with custom paths ([thesimplekid])

## [0.15.0](https://github.com/cashubtc/cdk/releases/tag/v0.15.0)

### Summary

Version 0.15.0 introduces **Wallet Sagas**, a major architectural improvement that brings the saga pattern to all wallet operations for robust error recovery and crash resilience. This release also adds async wallet operations support and NUT-26 (Payment Request Bech32m Encoding) for compatibility with BIP-321 and BIP-353 human-readable addresses.

Key highlights include:
- **Wallet Sagas**: All wallet operations (mint, melt, send, receive, swap) now use the saga pattern with type-state safety and automatic compensation actions
- **Melt Flow Redesign**: New two-phase prepare/confirm pattern for melts with `PreparedMelt`, similar to `PreparedSend`
- **Async Wallet Operations**: Non-blocking melt operations via `prefer` field - returns immediately with a `PendingMelt` future that can be awaited immediately OR dropped to complete via WebSocket notifications or background recovery
- **NUT-26**: Payment Request Bech32m Encoding support (CREQ-B format) - provides better QR code compatibility and enables integration with BIP-321/BIP-353 human-readable addresses
- **Breaking Change**: MultiMintWallet has been removed - use `WalletRepository` instead
- Authentication (NUT-21/NUT-22) is now always enabled - the `auth` feature flag has been removed
- Keyset V2 is now the default for new keysets

### Added
- cdk: Wallet saga pattern for all wallet operations (mint, melt, send, receive, swap) with type-state pattern and compensation actions ([thesimplekid]).
- cdk: `Wallet::recover_incomplete_sagas()` method to recover from interrupted operations and prevent proofs from being stuck in reserved states ([thesimplekid]).
- cdk: `Wallet::prepare_melt()` and `Wallet::prepare_melt_proofs()` to create `PreparedMelt` for two-phase melt operations ([thesimplekid]).
- cdk: `PreparedMelt` with `confirm()`, `confirm_with_options()`, `confirm_prefer_async()`, and `cancel()` methods for controlled melt execution ([thesimplekid]).
- cdk: `MeltConfirmOptions` to configure melt behavior (e.g., `skip_swap`) ([thesimplekid]).
- cdk: `MeltOutcome` enum with `Paid` (immediate completion) or `Pending` variants - `Pending` returns a `PendingMelt` that can be awaited immediately OR dropped to complete via WebSocket notifications or `Wallet::finalize_pending_melts()` ([thesimplekid]).
- cdk: `PendingMelt` struct that implements `IntoFuture` for awaiting async melt completion ([thesimplekid]).
- cdk: `Wallet::finalize_pending_melts()` to recover and complete pending melt operations after crash ([thesimplekid]).
- cdk: Async wallet operations support using `prefer` field in request body ([thesimplekid]).
- cdk: NUT-26 Payment Request Bech32m Encoding support (CREQ-B format as an alternative to NUT-18's CREQ-A) ([thesimplekid]).
- cdk: `WalletRepository` as a simpler replacement for MultiMintWallet - manages Wallet instances by mint URL and currency unit with direct access to Wallet methods ([asmo]).
- cdk: `WalletRepositoryBuilder` for constructing WalletRepository with configurable proxy, Tor, and database settings ([asmo]).
- cdk: `WalletConfig` for per-wallet customization of connectors, target proof counts, and metadata cache TTL ([asmo]).
- cdk: `TokenData` struct for extracting mint URL, proofs, and metadata from parsed tokens ([asmo]).
- cdk: Keyset V2 configuration with `use_keyset_v2` setting - defaults to V2 for new keysets while preserving existing keyset versions ([thesimplekid]).
- cdk: Input and output limits for swap, melt, and other transactions to prevent DoS attacks ([thesimplekid]).
- cdk: Glob pattern support for NUT-21/22 route validation ([thesimplekid]).
- cdk: `Wallet::fetch_mint_quote()` method to retrieve mint quote by ID ([asmo]).
- cdk-ldk-node: BIP39 mnemonic seed configuration ([asmo]).
- cdk-ldk-node: Configurable announcement addresses ([asmo]).
- cdk-ldk-node: Configurable logging settings ([asmo]).

### Changed
- cdk: **BREAKING** - Removed `MultiMintWallet` and all its methods - use `WalletRepository` instead for managing multiple wallets ([asmo]).
- cdk: **BREAKING** - Removed `auth` feature flag - authentication code (NUT-21/NUT-22) is now always compiled ([crodas]).
- cdk: Melt operations now use the saga pattern with type-state safety and automatic compensation on failure ([thesimplekid]).
- cdk: `PreparedMelt`, `PreparedSend`, and other prepared structs marked with `#[must_use]` to prevent accidental drops ([thesimplekid]).
- cashu: Default features are now off ([thesimplekid]).
- cdk-common: Abstracted HTTP client behind `cdk_common::HttpClient` ([crodas]).

### Fixed
- cdk: Fee conversion in payment backend ([thesimplekid]).
- cdk: Mint publishes quote back to unpaid state on failure ([thesimplekid]).
- cdk: Add error code for input and output limits ([thesimplekid]).
- cdk-sqlite: Correct SQLite connection pool size check ([crodas]).

### Removed
- cdk: MultiMintWallet and all associated methods ([asmo]).
- cdk: `auth` feature flag and all conditional compilation paths ([crodas]).

## [0.14.3](https://github.com/cashubtc/cdk/releases/tag/v0.14.3)

### Added
- cdk-ffi: Export token creation from raw bytes ([cloudsupper]).
### Fixed
- cdk: Batch proof witness queries in check_state to prevent pool exhaustion ([thesimplekid]).
- cdk-mint-rpc: Set payment_id and payment_amount when moving mint_quote into PAID state ([asmo]).
- cdk: Fix fee_ppk unit mismatch in select_exact_proofs ([thesimplekid]).
- cdk: Fix wallet restore gaps ([thesimplekid]).
## [0.14.2](https://github.com/cashubtc/cdk/releases/tag/v0.14.2)
### Added
- cdk-ffi: Add Payment Requests support ([thesimplekid]).
- cdk-ffi: Add multimint melt with mint functionality ([thesimplekid]).
- cdk-ffi: Add get wallets functionality ([thesimplekid]).
- cdk: Add MultiMintWallet function to check proofs state ([thesimplekid]).
- cdk: Add get_token_data and get_mint_keysets to MultiMintWallet ([thesimplekid]).
- cdk: Melt external support ([thesimplekid]).
### Changed
- cdk: Swap before melt ([thesimplekid]).
- cdk: Use try proof in swap within melt ([thesimplekid]).

### Fixed
- cdk-ffi: Check melt quote in FFI ([thesimplekid]).
- cdk: Use the client id from mint configuration ([lescuer97]).
- cdk: Fix proof selection with fees to ensure net amount meets target ([thesimplekid]).
- cdk: Do not remove melt quote ([thesimplekid]).
- cdk: Return TransactionUnbalanced error for empty swap inputs/outputs ([thesimplekid]).
- cdk: Fix connection pool resource initialization and path validation ([thesimplekid]).
- cdk: Fix WASM use web_time ([thesimplekid]).

## [0.14.1](https://github.com/cashubtc/cdk/releases/tag/v0.14.1)

### Added
- cdk: Add MultiMintWallet human-readable address melt quote support (BIP353 and Lightning address) ([thesimplekid]).
- cdk-ffi: Add metadata cache TTL configuration methods ([thesimplekid]).
### Changed
- cdk: Ensure mint info is loaded before quote operations ([thesimplekid]).
- cdk: Replace deferred database persistence with synchronous writes in mint metadata cache ([thesimplekid]).

### Added
- cdk: Add `get_all_mint_info` to MultiMintWallet ([thesimplekid]).

### Fixed
- cdk-ldk-node: Account for Lightning fee ([thesimplekid]).
- cdk-ffi: Fix postgres feature support ([thesimplekid]).
- cdk: Revert database contention prevention that caused issues ([thesimplekid]).

## [0.14.0](https://github.com/cashubtc/cdk/releases/tag/v0.14.0)
### Summary
This release focuses on reliability and robustness improvements across the codebase. The mint now implements saga patterns for both melt and swap operations, providing better error recovery and state consistency during these critical operations. Async melt processing has been added for improved throughput. The wallet gains a new Tor mint connector with isolated circuits support for enhanced privacy when communicating with mints, along with a MintMetadataCache that delivers significant performance improvements for key and metadata management. A new proof recovery mechanism automatically handles failed wallet operations. MultiMintWallet receives improvements including the ability to check and wait for mint quotes and configure internal wallets. NUT-11 SIG_ALL message aggregation has been updated to match the latest specification. On the infrastructure side, a generic pubsub module has been introduced in cdk-common, and cdk-ffi adds postgres support. Additional highlights include keyset amount tracking and SQL balance calculation optimization for improved performance, wallet functions to pay human readable addresses (BIP353 and Lightning address), invoice decoding for BOLT11 and BOLT12 in the FFI bindings, and a mutation testing infrastructure to ensure security-critical code coverage. The release also brings numerous bug fixes addressing database contention, HTLC witness handling, and quote state management.
### Added
- cdk: Add wallet functions to pay human readable addresses (BIP353 and Lightning address) ([thesimplekid]).
- cdk-ffi: Add invoice decoding for bolt11 and bolt12 ([thesimplekid]).
- cdk: Add keyset_amounts table to track issued and redeemed amounts for improved performance ([crodas]).
- cdk: Add melt quote state transition validation ([thesimplekid]).
- cdk: Add payment request and proof to transaction records ([thesimplekid]).
- cdk: Add WebSocket authentication support ([thesimplekid]).
- cdk: Add proof recovery mechanism for failed wallet operations ([crodas]).
- cdk-ffi: Added postgres support ([asmo]).
- cdk: Optimize SQL balance calculation ([vnprc]).
- cdk: Add tor mint connector for wallet with isolated circuits support ([lollerfirst]).
- cdk-common: Introduce a generic pubsub module ([crodas]).
- cdk: Add MultiMintWallet check and wait for mint quotes ([davidcaseria]).
- cdk: Allow passing metadata to a melt ([benthecarman]).
- cashu: Include supported amounts instead of assuming the power of 2 ([crodas]).
- test: Add mutation testing infrastructure and security-critical coverage ([thesimplekid]).
### Changed
- cdk: Introduce MintMetadataCache for efficient key and metadata management ([crodas]).
- cdk: Implement saga pattern for melt operations ([thesimplekid]).
- cdk: Implement saga pattern for swap operations ([thesimplekid]).
- cdk: Async melt processing ([thesimplekid]).
- cdk: Extract keyset key loading into helper method ([thesimplekid]).
- cdk: Update Wallet::fetch_mint_info ([crodas]).
- cdk-ffi: Update FFI Database Objects to Records ([davidcaseria]).
- cdk: Redesign Lightning invoice creation and display with better UX and status handling ([erik]).
- cdk: Configure internal Wallets of a MultiMintWallet ([davidcaseria]).
- cdk-ffi: Split uniffi types into multiple mods ([davidcaseria]).
- cdk-ffi: Make Uniffi Records Codable in Swift ([davidcaseria]).
- cdk: Replace proof swap with state check in error recovery ([crodas]).
- cdk: Simplify mint addition in MultiMintWallet ([thesimplekid]).
- cdk: Update NUT-11 SIG_ALL message aggregation per spec ([SatsAndSports]).
- cdk: Remove delete functions for quotes ([thesimplekid]).

### Fixed
- cdk: Enable pure environment variable configuration for Lightning backends ([thesimplekid]).
- cdk: Prevent database contention in metadata cache load operations ([crodas]).
- cdk: Allow starting insecure mint server ([thesimplekid]).
- cdk: Load keyset keys from database to prevent duplicate insertions ([thesimplekid]).
- cdk: Fix missing try_proof_operation_or_reclaim wrapping of a swap ([crodas]).
- cdk: Don't read keys from the database unnecessarily ([crodas]).
- cdk: Return actual error from get_payment_quote ([gudnuf]).
- cdk: Require 0 signatures for HTLC with no pubkeys specified ([thesimplekid]).
- cdk: Fix NUT-14 disabled in info ([thesimplekid]).
- cdk: Check the removed_ys argument before creating the delete query ([asmo]).
- cdk: Add parent directory validation before database creation ([thesimplekid]).
- cashu: Skip serializing empty NUT15 settings in mint info ([thesimplekid]).
- cdk: Fix bug with websocket close ([crodas]).
- cdk: Fix htlc witness deserialization ([stefanbitcr]).
- cdk-lnbits: Fix msats error handling ([thesimplekid]).
- cdk: Handle fiat melt amount conversions ([gudnuf]).
- cdk: Only settle same unit quote internally ([gudnuf]).
- cdk: Revert redis cache removal ([thesimplekid]).
- cdk: Improve add transaction handling ([thesimplekid]).
- cdk: Read the latest mint quote status in a transaction to avoid race conditions ([crodas]).
- cdk: Fix websocket issues and mint quotes ([crodas]).
- cashu: Fix PreMintSecrets into_iter() ([codingpeanut157]).

## [0.13.4](https://github.com/cashubtc/cdk/releases/tag/v0.13.4)

### Added
- cdk-lnbits: Update LNbits integration ([thesimplekid]).
- cdk: Clean witness data ([thesimplekid]).
## [0.13.3](https://github.com/cashubtc/cdk/releases/tag/v0.13.3)
### Fixed
- cdk-lnbits: Fix lnbits fee calc ([thesimplekid]).
## [0.13.2](https://github.com/cashubtc/cdk/releases/tag/v0.13.2)
### Added
- cashu: Add spending-condition inspection helpers and token_secrets() ([lollerfirst]).
### Changed
- cdk: Make sorting Transactions a stable sort ([benthecarman]).
- Updated stable Rust to 1.85.0 ([thesimplekid]).

### Fixed
- cdk-lnbits: Add websocket reconnection with exponential backoff ([thesimplekid]).
- cdk: Add parent directory validation before database creation ([thesimplekid]).
- cashu: Skip serializing empty NUT15 settings in mint info ([lollerfirst]).
- cdk: Improve Melted error handling and add debug logging ([thesimplekid]).
- cdk: Read the latest mint quote status in a transaction to avoid race conditions ([crodas]).

## [0.13.1](https://github.com/cashubtc/cdk/releases/tag/v0.13.1)

### Fixed
- cdk: Only settle same unit quote internally ([gudnuf]).
- cdk-cli: Show amounts correctly ([thesimplekid]).
- cdk-lnbits: Fix msats error handling ([thesimplekid]).

### Changed
- cdk: Simplify mint addition in MultiMintWallet by removing unnecessary mint info fetching and keyset refresh ([thesimplekid]).
- cdk-ffi: Make UniFFI Records Codable in Swift ([davidcaseria]).

## [0.13.0](https://github.com/cashubtc/cdk/releases/tag/v0.13.0)

### Summary

Version 0.13.0 marks a major milestone for mobile development with the introduction of comprehensive native mobile bindings that enable building Cashu wallets for iOS and Android using Swift and Kotlin. The release introduces cdk-ffi, a new Foreign Function Interface crate that provides UniFFI-based bindings for Swift, Kotlin, and Python, with full wallet functionality including multi-mint support, BOLT12 payments, BIP-353 address resolution, and advanced features like P2PK conditions and authentication. Mobile bindings are distributed through dedicated repositories at https://github.com/cashubtc/cdk-kotlin and https://github.com/cashubtc/cdk-swift that provide native package management for Android/JVM and iOS/macOS platforms respectively. The release also delivers significant infrastructure improvements including an event-driven payment architecture with real-time notifications, enhanced database layer with generic key-value storage, improved HTTP transport with proxy support and BIP-353 DNS resolution, and new operational features like Prometheus metrics collection and dedicated authentication database support.

### Added
- cdk-common: New `Event` enum for payment event handling with `PaymentReceived` variant ([thesimplekid]).
- cdk-common: Added `payment_method` field to `MeltQuote` struct for tracking payment method type ([thesimplekid]).
- cdk-sql-common: Database migration to add `payment_method` column to melt_quote table for SQLite and PostgreSQL ([thesimplekid]).
- cdk-common: New `MintKVStoreDatabase` trait providing generic key-value storage functionality for mint databases ([thesimplekid]).
- cdk-common: Added `KVStoreTransaction` trait for transactional key-value operations with read, write, remove, and list capabilities ([thesimplekid]).
- cdk-common: Added validation functions for KV store namespace and key parameters with ASCII character and length restrictions ([thesimplekid]).
- cdk-common: Added comprehensive test module for KV store functionality with transaction and isolation testing ([thesimplekid]).
- cdk-sql-common: Database migration to add `kv_store` table for generic key-value storage in SQLite and PostgreSQL ([thesimplekid]).
- cdk-sql-common: Implementation of `MintKVStoreDatabase` trait for SQL-based databases with namespace support ([thesimplekid]).
- cdk-common: Added `quote_id` field to `Transaction` struct for tracking associated mint or melt quote IDs ([thesimplekid]).
- cdk-sql-common: Database migration to add `quote_id` column to transactions table for SQLite and PostgreSQL ([thesimplekid]).
- cdk: Added `amount_mintable()` helper and stricter mint quote validation ([thesimplekid]).
- cdk-sql-common: Added persistent `melt_request` storage with associated blinded messages; new migrations for SQLite and PostgreSQL ([thesimplekid]).
- cdk-cln: Persist last `pay_index` in the mint KV store to avoid missed events across restarts ([thesimplekid]).
- cdk: HTTP subscriptions emit BOLT12 notifications per NUT-17 ([crodas]).
- cdk: DNS TXT resolution in HttpTransport and MintConnector for BIP‑353 lookups ([crodas]).
- cdk-ffi: Wallet FFI bindings and async constructors ([davidcaseria]).
- cdk-prometheus: New metrics crate and optional embedded Prometheus server; integrated metrics across HTTP, database, payments, and mint (feature: `prometheus`) ([asmo]).
- cdk-mintd: Optional Prometheus metrics server with configurable address/port via config and env vars (feature: `prometheus`) ([thesimplekid]).
- cdk-ldk-node: Web UI improvements (dynamic status, navigation, mobile support) ([erik]).
- cdk-postgres: Dedicated auth database support with separate schema and migrations when auth is enabled ([thesimplekid]/[asmo]).
### Changed
- cdk-common: Refactored `MintPayment` trait method `wait_any_incoming_payment` to `wait_payment_event` with event-driven architecture ([thesimplekid]).
- cdk-common: Updated `wait_payment_event` return type to stream `Event` enum instead of `WaitPaymentResponse` directly ([thesimplekid]).
- cdk: Updated mint payment handling to process payment events through new `Event` enum pattern ([thesimplekid]).
- cashu: Updated BOLT12 payment method specification from NUT-24 to NUT-25 ([thesimplekid]).
- cdk: Updated BOLT12 import references from nut24 to nut25 module ([thesimplekid]).
- cdk: Do not fallback from WebSocket to HTTP on first error in subscriptions; retry only when appropriate ([crodas]).
- cdk: Abstracted HTTP Transport; centralized `pay_request` logic into the cdk library ([lollerfirst]).
- cdk: MultiMintWallet refactor for clearer APIs and behavior when managing multiple mints ([davidcaseria]/[thesimplekid]).
- cdk: Treat `None` proxy host matcher as "apply to all hosts" for HTTP transport ([lollerfirst]).
- cdk: QuoteId handling unified as string in APIs and storage ([thesimplekid]).
- cdk-axum: Close WebSocket connections sooner on shutdown/errors to avoid dangling clients ([crodas]).
- cdk-sql-common: Consistent ordering for SQL migrations and build uses `OUT_DIR` for embedded migration files ([vnprc]).
- cdk-signatory: Updated protobuf to latest spec and added signatory-related DB migrations ([crodas]).
- cdk-redb: Bumped dependency version ([thesimplekid]).

### Fixed
- cdk: Wallet melt track and use payment method from quote for BOLT11/BOLT12 routing ([thesimplekid]).
- cdk: Improve error response details and mapping across HTTP/WS paths ([thesimplekid]).
- cdk: Fix config being overwritten on startup in certain scenarios ([thesimplekid]).
- cdk: WASM compatibility fixes for HTTP subscriptions and time handling (use `instant`) ([gudnuf]).
- cdk-postgres: Fix reconnection in connection pool and migration prefixes.
- cdk: Check keyset max order when generating/using keysets ([thesimplekid]).
- cdk: Correct error code returned for duplicate signature conditions ([lollerfirst]).
- cdk: Ensure all mint quotes are returned in listings ([thesimplekid]).
- cdk-axum: Improve error response detail structure ([thesimplekid]).


## [0.12.1](https://github.com/cashubtc/cdk/releases/tag/v0.12.1)

### Fixed
- cdk-postgres: TLS support for PostgreSQL connections ([asmogo]).
- cdk: patch sha-512 derivation -> sha-256 derivation ([lollerfirst]).

## [0.12.0](https://github.com/cashubtc/cdk/releases/tag/v0.12.0)

### Summary

Version 0.12.0 delivers end-to-end BOLT12 offers and payments, adds BIP‑353 address resolution for BOLT12 payments, and introduces cdk-ldk-node, an integrated Lightning backend that lets a single binary run both a Cashu mint and a Lightning node with full BOLT11 and BOLT12 support. It also adds a local, admin-focused web UI for cdk-ldk-node with dashboards for channels, invoices and offers, payments, and on-chain activity. On the data layer, the release expands storage with PostgreSQL via the new cdk-postgres crate and accelerates the shared SQL stack (cdk-sql-common) with statement caching and structured, namespaced/global migrations. Operationally, the mint now exposes explicit start and stop lifecycle methods, enabling graceful startup and shutdown of background services. Wallet keyset management has been clarified with renamed APIs that separate local storage from network fetches—making load_mint_keysets the primary entry point for token operations—and the MSRV is updated to 1.85.0.

### Added
- dev: Goose recipes for changelog and commit message generation with Just commands ([thesimplekid]).
- cashu: `KeySetInfos` type alias and `KeySetInfosMethods` trait for filtering keysets ([thesimplekid]).
- cdk: Mint lifecycle management with `start()` and `stop()` methods for graceful background service control ([thesimplekid]).
- cdk: Background task management for invoice payment monitoring with proper shutdown handling ([thesimplekid]).
- cashu: NUT-19 support in the wallet ([crodas]).
- cdk: SIG_ALL support for swap and melt operations ([thesimplekid]).
- cdk-sql-common: Add cache to SQL statements for better performance ([crodas]).
- cdk-integration-tests: New binary `start_fake_auth_mint` for testing fake mint with authentication ([thesimplekid]).
- cdk-integration-tests: New binary `start_fake_mint` for testing fake mint instances ([thesimplekid]).
- cdk-integration-tests: New binary `start_regtest_mints` for testing regtest mints ([thesimplekid]).
- cdk-integration-tests: Shared utilities module for common integration test functionality ([thesimplekid]).
- cdk-redb: Database migration to increment keyset counters by 1 for existing keysets with counter > 0 ([thesimplekid]).
- cdk-sql-common: Database migration to increment keyset counters by 1 for existing keysets with counter > 0 ([thesimplekid]).
- cdk-ldk-node: New Lightning backend implementation using LDK Node for improved Lightning Network functionality ([thesimplekid]).
- cdk-ldk-node: Local web management UI (dashboard, channels, invoices/offers, payments, on‑chain). Intended for localhost/admin use only; do not expose publicly ([thesimplekid]/[erik]).
- cdk-common: Added `start()` and `stop()` methods to `MintPayment` trait for payment processor lifecycle management ([thesimplekid]).
- cdk-mintd: Added LDK Node backend support with comprehensive configuration options ([thesimplekid]).
- cdk-postgres: Postgres Database for mint and wallet ([crodas]).
- cdk: BOLT12 mint quote WebSocket subscriptions (NUT-17) ([crodas]).
- cdk: Future streams for payments and minting proofs ([crodas]).
- cdk: Log-to-file support ([thesimplekid]).
- cdk(wallet): BIP-353 support ([thesimplekid]).
- security: Zeroize secrets on drop ([vnprc]).
### Changed
- cdk-common: Modified `Database::get_keyset_counter` trait method to return `u32` instead of `Option<u32>` for simpler keyset counter handling ([thesimplekid]).
- cdk: Refactored wallet keyset management methods for better clarity and separation of concerns ([thesimplekid]).
- cdk: Renamed `get_keyset_keys` to `fetch_keyset_keys` to indicate network operation ([thesimplekid]).
- cdk: Renamed `get_active_mint_keyset` to `fetch_active_keyset` for consistency ([thesimplekid]).
- cdk: Updated `get_active_mint_keysets` to `refresh_keysets` with improved keyset refresh logic ([thesimplekid]).
- cdk: Improved `load_mint_keysets` method to be the primary method for getting keysets for token operations ([thesimplekid]).
- cdk: Enhanced keyset management with better offline/online operation separation ([thesimplekid]).
- cdk: Updated method documentation to clarify storage vs network operations ([thesimplekid]).
- cdk: Refactored invoice payment monitoring to use centralized lifecycle management instead of manual task spawning ([thesimplekid]).
- cdk: Enhanced mint startup to initialize payment processors before starting background services ([thesimplekid]).
- cdk: Improved mint shutdown to gracefully stop payment processors alongside background services ([thesimplekid]).
- cdk-mintd: Updated to use new mint lifecycle methods for improved service management ([thesimplekid]).
- cdk-integration-tests: Updated test utilities to use new mint lifecycle management ([thesimplekid]).
- cdk: HTTP retry only on transport errors ([crodas]).
- cdk-lnbits: Migrate to LNBits v1 websocket API and remove pre-v1 code paths ([thesimplekid]).
- cdk-cln: Use millisatoshis (msats) for amounts ([thesimplekid]).
- cdk: NUT-20 support toggle in mint builder configuration ([thesimplekid]).
- cashu/cdk: New secret derivation per updated spec ([lollerfirst]).
- cdk-sqlite: Introduce `cdk-sql-common` crate for shared SQL storage codebase ([crodas]).
- cdk-sqlite: Rename `still_active` to `stale` for better clarity ([crodas]).
- cdk-integration-tests: Refactored regtest setup to use Rust binaries instead of shell scripts ([thesimplekid]).
- cdk-integration-tests: Improved environment variable handling for test configurations ([thesimplekid]).
- cdk-integration-tests: Enhanced CLN client connection with retry logic ([thesimplekid]).
- cdk-integration-tests: Updated integration tests to use proper temp directory management ([thesimplekid]).
- cdk-integration-tests: Simplified regtest shell scripts to use new binaries ([thesimplekid]).
- crates/cdk-mintd: Moved mintd library functions to separate module for better organization and testability ([thesimplekid]).
- dev/docker: Switch base image to Debian Trixie ([thesimplekid]).
- Updated MSRV to 1.85.0 ([thesimplekid]).
- dev: Simplified Nix flake configuration by removing specific dependency version constraints from MSRV shell hook ([thesimplekid]).

### Fixed
- cashu: Fixed CurrencyUnit custom units preserving original case instead of being converted to uppercase ([thesimplekid]).
- cdk: Fix P2PK spending-condition validation and requirements ([thesimplekid]).
- cdk: Fixed BOLT12 missing payments notifications ([crodas]).
- cdk-axum/mint: Fix BOLT12 WebSocket behavior on mint ([thesimplekid]).
- cdk-lnbits: Fix payment check and unit handling ([thesimplekid]).
- cdk-sqlite: Fix `get_mint_quote_by_request_lookup_id` function synchronization ([crodas]).
- cdk-sqlite: Reduce mmap_size to 5 MiB to avoid resource issues ([thesimplekid]).
- cdk: Remove unwrap in startup checks ([thesimplekid]).
- cdk: Allow paid and issued BOLT12 quotes to settle internally ([gudnuf]).
- cdk: Include change in melt quote state updates ([thesimplekid]).
- cdk-mintd/axum: Pass auth config from mintd through to axum correctly ([thesimplekid]).

### Migration
- cdk-sql-common: Improve migrations with namespaced and global migrations support ([crodas]).


## [0.11.1](https://github.com/cashubtc/cdk/releases/tag/v0.11.1)

## [0.11.0](https://github.com/cashubtc/cdk/releases/tag/v0.11.0)

### Summary

Version 0.11.0 brings significant architectural changes to enhance database reliability and performance. The major changes include:

1. **Database Engine Change**: Replaced `sqlx` with `rusqlite` as the SQLite database driver and removed support for `redb`. This change provides better performance and reliability for database operations.

2. **Transaction Management**: Introduced robust database transaction support that encapsulates all database changes. The new Transaction trait implements a rollback operation on Drop unless explicitly committed, ensuring data integrity.

3. **Race Condition Prevention**: Added READ-and-lock operations to securely read and lock records from the database for exclusive access, preventing race conditions in concurrent operations.

### ⚠️ Important Migration Note for redb Users
If you are currently running a mint with redb, you must migrate to SQLite before upgrading to v0.11. Follow these steps:

1. Stop your current mint
2. Back up your database
3. Use the migration script available at: https://github.com/cashubtc/cdk/blob/main/misc/convert_redb_to_sqlite.sh
4. Update your config file to target the SQLite database engine
5. Start your mint with v0.11


### Added
- cdk-lnbits: Support lnbits v1 and pre-v1 [PR](https://github.com/cashubtc/cdk/pull/802) ([thesimplekid]).
- Support for Keyset v2 [PR](https://github.com/cashubtc/cdk/pull/702) ([lollerfirst]).
- Add option to limit the token size of a send [PR](https://github.com/cashubtc/cdk/pull/855) ([davidcaseria]).
- Database transaction support [PR](https://github.com/cashubtc/cdk/pull/826) ([crodas]).
- Support for multsig refund [PR](https://github.com/cashubtc/cdk/pull/860) ([thesimplekid]).
- Convert unit helper fn [PR](https://github.com/cashubtc/cdk/pull/856) ([davidcaseria]).
### Changed
- cdk-sqlite: remove sqlx in favor of rusqlite ([crodas]).
- cdk-lnd: use custom tonic gRPC instead of fedimint-tonic-grpc [PR](https://github.com/cashubtc/cdk/pull/831) ([thesimplekid]).
- cdk-cln: remove the us of mutex on cln client [PR](https://github.com/cashubtc/cdk/pull/832) ([thesimplekid]).

### Fixed
- mint start up check was not checking unpaid quotes [PR](https://github.com/cashubtc/cdk/pull/844) ([gudnuf]).
- Naming of blinded_message column on blind_signatures was y [PR](https://github.com/cashubtc/cdk/pull/845) ([thesimplekid]).
- cdk-cli: Create wallets for non sat units if supported [PR](https://github.com/cashubtc/cdk/pull/841) ([thesimplekid]).

### Removed
- cdk-redb support for the mint [PR](https://github.com/cashubtc/cdk/pull/787) ([thesimplekid]).
- cdk-sqlite remove unused melt_request table [PR](https://github.com/cashubtc/cdk/pull/819) ([crodas])


## [0.10.1](https://github.com/cashubtc/cdk/releases/tag/v0.10.1)
### Fix
- Set mint version when mint rpc is enabled [PR](https://github.com/cashubtc/cdk/pull/803) ([thesimplekid]).
- `cdk-signatory` is optional for wallet [PR](https://github.com/cashubtc/cdk/pull/815) ([thesimplekid]).

## [0.10.0](https://github.com/cashubtc/cdk/releases/tag/v0.10.0)
### Added
- SignatoryManager service [PR](https://github.com/cashubtc/cdk/pull/509) ([crodas]).
- Mint URL flag option [PR](https://github.com/cashubtc/cdk/pull/765) ([thesimplekid]).
- Export NUT-06 supported settings field [PR](https://github.com/cashubtc/cdk/pull/764) ([davidcaseria]).
- Docker build workflow for arm64 images [PR](https://github.com/cashubtc/cdk/pull/770) ([asmo]).
### Changed
- cdk-redb: Removed mint storage functionality to be wallet-only ([thesimplekid]).
- Updated Nix flake to 25.05 and removed Nix cache [PR](https://github.com/cashubtc/cdk/pull/769) ([thesimplekid]).
- Updated dependencies [PR](https://github.com/cashubtc/cdk/pull/761) ([thesimplekid]).
- Refactored NUT-04 and NUT-05 [PR](https://github.com/cashubtc/cdk/pull/749) ([thesimplekid]).
- Updated Nix flake to 25.05 and removed Nix cache [PR](https://github.com/cashubtc/cdk/pull/769) ([thesimplekid]).

## [0.9.3](https://github.com/cashubtc/cdk/releases/tag/v0.9.3)
### Changed
- Melt will perform swap before attempting to melt if exact amount is not available [PR](https://github.com/cashubtc/cdk/pull/793) ([crodas]).

### Fixed
- Handle old nut15 format to keep compatibility with older nutshell version [PR](https://github.com/cashubtc/cdk/pull/794) ([thesimplekid]).

## [0.9.2](https://github.com/cashubtc/cdk/releases/tag/v0.9.2)
### Added
- HTLC from hash support [PR](https://github.com/cashubtc/cdk/pull/753) ([thesimplekid]).
- Optional transport and NUT-10 secret on payment request [PR](https://github.com/cashubtc/cdk/pull/744) ([thesimplekid]).
- Multi-part payments support in cdk-cli [PR](https://github.com/cashubtc/cdk/pull/743) ([thesimplekid]).
### Changed
- Refactored Lightning module to use common types [PR](https://github.com/cashubtc/cdk/pull/751) ([thesimplekid]).
- Updated LND to support mission control and improved requery behavior [PR](https://github.com/cashubtc/cdk/pull/746) ([lollerfirst]).

### Fixed
- NUT-18 payment request encoding/decoding [PR](https://github.com/cashubtc/cdk/pull/758) ([thesimplekid]).
- Mint URL trailing slash handling [PR](https://github.com/cashubtc/cdk/pull/757) ([thesimplekid]).
- Get spendable to return witness [PR](https://github.com/cashubtc/cdk/pull/756) ([thesimplekid]).
- Melt start up check [PR](https://github.com/cashubtc/cdk/pull/745) ([thesimplekid]).
- Race conditions with proof state updates ([crodas]).

## [0.9.1](https://github.com/cashubtc/cdk/releases/tag/v0.9.1)
### Fixed
- Remove URLs in gRPC management interface ([thesimplekid]).
- Only count signatures from unique pubkeys ([thesimplekid]).
- Race conditions with proof state updates ([crodas]).
- Debug print of Info struct ([thesimplekid]).
- Correct mnemonic hashing in Debug implementation ([thesimplekid]).

### Changed
- Updated lnbits-rs to 0.5.0 ([Darrell]).
- Update stable Rust to 1.86.0 ([thesimplekid]).
- Added CORS headers in responses [PR](https://github.com/cashubtc/cdk/pull/719) ([lollerfirst]).
- Mint should not enforce expiry ([thesimplekid]).
- Ensure unique proofs when calculating token value ([thesimplekid]).

## [0.9.0](https://github.com/cashubtc/cdk/releases/tag/v0.9.0)
### Added
- Amountless invoices [NUT](https://github.com/cashubtc/nuts/pull/173) [PR](https://github.com/cashubtc/cdk/pull/497) ([thesimplekid]).
- `create_time`, `paid_time` to mint and melt quotes [PR](https://github.com/cashubtc/cdk/pull/708) ([thesimplekid]).
- cdk-mint-rpc: Added get mint and melt quotes ttl [PR](https://github.com/cashubtc/cdk/pull/716) ([thesimplekid]).
### Changed
- cashu: Move wallet mod to cdk-common ([thesimplekid]).
- Export Mint DB Traits [PR](https://github.com/cashubtc/cdk/pull/710) ([davidcaseria]).
- Move Mint and Melt quote to `cdk` commit from `cashu` [PR](https://github.com/cashubtc/cdk/pull/665) ([thesimplekid]).

### Fixed
- Creation of memory sqlite db [PR](https://github.com/cashubtc/cdk/pull/707) ([crodas]).
- cdk-cli: Ensure auth wallet is created before attempting to mint pending [PR](https://github.com/cashubtc/cdk/pull/704) ([thesimplekid]).
- cdk-mint-rpc: Adding mint urls was not updating correctly [PR](https://github.com/cashubtc/cdk/pull/716) ([thesimplekid]).
- cdk-mint-rpc: Fixed setting long description [PR](https://github.com/cashubtc/cdk/pull/716) ([thesimplekid]).


## [v0.8.1](https://github.com/cashubtc/cdk/releases/tag/v0.8.1)
### Fixed
- cashu: Handle url with paths [PR](https://github.com/cashubtc/cdk/pull/678) ([benthecarman]).

### Changed
- cdk: Export `MintKeySetInfo` [PR](https://github.com/cashubtc/cdk/pull/673) ([davidcaseria]).

## [v0.8.0](https://github.com/cashubtc/cdk/releases/tag/v0.8.0)
### Fixed
- cdk: Proof matches conditions was not matching payment conditions correctly ([thesimplekid]).
- cdk: Updating mint_url would remove proofs when we want to keep them ([ok300]).
- Wallet: Fix ability to receive cashu tokens that include DLEQ proofs ([ok300]).
- cdk-sqlite: Wallet was not storing dleq proofs ([thesimplekid]).

### Changed
- Updated MSRV to 1.75.0 ([thesimplekid]).
- cdk-sqlite: Do not use `UPDATE OR REPLACE` ([crodas]).
- cdk: Refactor keyset init ([lollerfirst]).
- Feature-gated lightning backends (CLN, LND, LNbits, FakeWallet) for selective compilation ([thesimplekid]).
- cdk-sqlite: Update sqlx to 0.7.4 ([benthecarman]).
- Unifies and optimizes the proof selection algorithm to use Wallet::select_proofs ([davidcaseria]).
- Wallet::send now requires a PreparedSend ([davidcaseria]).
- WalletDatabase proof state update functions have been consolidated into update_proofs_state ([davidcaseria]).
- Moved `MintQuote` and `MeltQuote` from `cashu` to `cdk-common` ([thesimplekid]).

### Added
- Added redb feature to mintd in order to meet MSRV target ([thesimplekid]).
- cdk-sqlite: In memory sqlite database ([crodas]).
- Add `tos_url` to `MintInfo` ([nodlAndHodl]).
- cdk: Add tos_url setter to `MintBuilder` ([thesimplekid]).
- Added optional "request" and "unit" fields to MeltQuoteBolt11Response [NUT Change](https://github.com/cashubtc/nuts/pull/235) ([thesimplekid]).
- Added optional "amount" and "unit" fields to MintQuoteBolt11Response [NUT Change](https://github.com/cashubtc/nuts/pull/235) ([thesimplekid]).
- Compile-time error when no lightning backend features are enabled ([thesimplekid]).
- Add support for sqlcipher ([benthecarman]).
- Payment processor ([thesimplekid]).
- Payment request builder ([thesimplekid]).
- Sends should be initiated by calling Wallet::prepare_send ([davidcaseria]).
- A SendOptions struct controls optional functionality for sends ([davidcaseria]).
- Allow Amount splitting to target a fee rate amount ([davidcaseria]).
- Utility functions for Proofs ([davidcaseria]).
- Utility functions for SendKind ([davidcaseria]).
- Completed checked arithmetic operations for Amount (i.e., checked_mul and checked_div) ([davidcaseria]).
### Removed
- Remove support for Memory Database in cdk ([crodas]).
- Remove `AmountStr` ([crodas]).
- Remove `get_nostr_last_checked` from `WalletDatabase` ([thesimplekid]).
- Remove `add_nostr_last_checked` from `WalletDatabase` ([thesimplekid]).
## [cdk-mintd:v0.7.4](https://github.com/cashubtc/cdk/releases/tag/cdk-mintd-v0.7.4)
### Changed
- cdk-mintd: Update to cdk v0.7.2 ([thesimplekid]).

## [cdk:v0.7.2](https://github.com/cashubtc/cdk/releases/tag/cdk-v0.7.2)
### Fixed
- cdk: Ordering of swap verification checks ([thesimplekid]).

## [cdk-mintd-v0.7.2](https://github.com/cashubtc/cdk/releases/tag/cdk-mintd-v0.7.2)
### Fixed
- cdk-mintd: Fixed mint and melt error on mint initialized with RPC interface disabled ([ok300]).


## [v0.7.1](https://github.com/cashubtc/cdk/releases/tag/v0.7.1)
### Changed
- cdk: Debug print of `Id` is hex ([thesimplekid]).
- cdk: Debug print of mint secret is the hash ([thesimplekid]).
- cdk: Use check_incoming payment on attempted mint or check mint quote ([thesimplekid]).
- cdk-cln: Use `call_typed` for cln rpc calls ([daywalker90]).

### Added
- cdk: Mint builder add ability to set custom derivation paths ([thesimplekid]).
### Fixed
- cdk-cln: Return error on stream error ([thesimplekid]).
## [v0.7.0](https://github.com/cashubtc/cdk/releases/tag/v0.7.0)
### Changed
- Moved db traits to `cdk-common` ([crodas]).
- Moved other common types to `cdk-common` ([crodas]).
- `Wallet::mint` returns the minted `Proofs` and not just the amount ([davidcaseria]).

### Added
- `Token::to_raw_bytes` serializes generic token to raw bytes ([lollerfirst]).
- `Token::try_from` for `Vec<u8>` constructs a generic token from raw bytes ([lollerfirst]).
- `TokenV4::to_raw_bytes()` serializes a TokenV4 to raw bytes following the spec ([lollerfirst]).
- `Wallet::receive_raw` which receives raw binary tokens ([lollerfirst]).
- cdk-mint-rpc: Mint management gRPC client and server ([thesimplekid]).
- cdk-common: cdk specific types and traits ([crodas]).
- cashu: Core types and functions defined in NUTs ([crodas]).
### Fixed
- Multimint unit check when wallet receiving token ([thesimplekid]).
- Mint start up with most recent keyset after a rotation ([thesimplekid]).
## [cdk-v0.6.1, cdk-mintd-v0.6.2](https://github.com/cashubtc/cdk/releases/tag/cdk-mintd-v0.6.1)
### Fixed
- cdk: Missing check on mint that outputs equals the quote amount ([thesimplekid]).
- cdk: Reset mint quote status if in state that cannot continue ([thesimplekid]).
## [v0.6.1](https://github.com/cashubtc/cdk/releases/tag/cdk-v0.6.1)
### Added
- cdk-mintd: Get work-dir from env var ([thesimplekid]).
## [v0.6.0](https://github.com/cashubtc/cdk/releases/tag/v0.6.0)
### Changed
- cdk: Enforce `quote_id` to uuid type in mint ([tdelabro]).
- cdk: Refactor wallet mint connector ([ok300]).

### Added
- cdk: `NUT19` Settings in `NUT06` info ([thesimplekid]).
- cdk: `NUT17` Websocket support for wallet ([crodas]).
- cdk-axum: Redis cache backend ([crodas]).
- cdk-mints: Get mint settings from env vars ([thesimplekid]).
- cdk-axum: HTTP compression support ([ok300]).
### Fixed
- cdk-sqlite: Keyset counter was overwritten when keyset was fetched from mint ([thesimplekid]).
- cdk-cli: On `mint` use `unit` from cli args ([thesimplekid]).
- cdk-cli: On `restore` create `wallet` if it does not exist ([thesimplekid]).
- cdk: Signaling support for optional nuts ([thesimplekid]).
- cdk-phd: Check payment has valid uuid ([thesimplekid]).
## [v0.5.0](https://github.com/cashubtc/cdk/releases/tag/v0.5.0)
### Changed
- cdk: Bump `bitcoin` to `0.32.2` ([prusnak]).
- cdk: Bump `lightning-invoice` to `0.32.2` ([prusnak]).
- cdk: Bump `lightning` to `0.0.124` ([prusnak]).
- cdk: `PaymentMethod` as a `non_exhaustive` enum ([thesimplekid]).
- cdk: `CurrencyUnit` as a `non_exhaustive` enum ([thesimplekid]).
- cdk: Enforce token is single mint ([thesimplekid]).
- cdk: Mint will return change for over paid melt even over fee reserve ([davidcaseria]).
- cdk: Refactor ln_backeds to be on the `cdk::Mint` and not with axum ([thesimplekid]).
- cdk: Change is returned in the check quote response ([thesimplekid]).
- cdk: Move unit conversion util fn to amount module ([davidcaseria]).
- cdk: Remove spent proofs from db when check state is called ([mubarak23]).
- cdk: Use `MintUrl` directly in wallet client ([ok300]).
- cdk-cli: Change cdk-cli pay command to melt ([mubarak23]).
- cdk: Rename `Wallet::get_proofs` to `Wallet::get_unspent_proofs` ([ok300]).
- cdk: `Id` to `u32` changed from `TryFrom` to `From` ([vnprc]).


### Added
- cdk: Added description to `MintQuoteBolt11Request` ([lollerfirst]).
- cdk(wallet): Added description to `mint_quote` ([lollerfirst]).
- cdk: Add `amount` and `fee_paid` to `Melted` ([davidcaseria]).
- cdk: Add `from_proofs` on `Melted` ([davidcaseria]).
- cdk: Add unit on `PaymentResponse` ([thesimplekid]).
- cdk: Add description for mint quote ([lollerfirst]).
- cdk-axum: Add cache to some endpoints ([lollerfirst]).
- cdk: Add Proofs trait ([ok300]).
- cdk: Wallet verifies keyset id when first fetching keys ([thesimplekid]).
- cdk-mintd: Add swagger docs ([ok300]).
- cdk: NUT18 payment request support ([thesimplekid]).
- cdk: Add `Wallet::get_proofs_with` ([ok300]).
- cdk: Mint NUT-17 Websocket support ([crodas]).
### Removed
- cdk: Remove `MintMeltSettings` since it is no longer used ([lollerfirst]).
- cdk: `PaymentMethod::Custom` ([thesimplekid]).
- cdk: Remove deprecated `MeltBolt11Response` ([thesimplekid]).
### Fixed
- cdk: Check of inputs to include fee ([thesimplekid]).
- cdk: Make unit mandatory in tokenv4 ([ok300]).
## [v0.4.0](https://github.com/cashubtc/cdk/releases/tag/v0.4.0)
### Changed
- cdk: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-axum: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-strike: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-lnbits: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-phoenixd: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-fake-wallet: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-cln: Reduce MSRV to 1.63.0 ([thesimplekid]).
- cdk-sqlite: Reduce MSRV to 1.66.0 ([thesimplekid]).
- cdk-redb: Reduce MSRV to 1.66.0 ([thesimplekid]).
- cdk: Format url base lowercase ([callebtc]).
- cdk: Use CDK error type instead of mint and wallet specific ([thesimplekid]).
- cdk-cli: Tokenv4 error print diagnostic notation ([ok300]).
- cdk-redb: Remove use of mutex ([thesimplekid]).

### Added
- cdk: Multiple error types ([thesimplekid]).
### Fixed
- cdk(mint): Use checked addition on amount to ensure there is no overflow ([thesimplekid]).
### Removed
- cdk(wallet): Removed CDK wallet error ([thesimplekid]).
- cdk(mint): Removed CDK mint error ([thesimplekid]).
## [v0.3.0](https://github.com/cashubtc/cdk/releases/tag/v0.3.0)
### Changed
- cdk(wallet): `fn send` returns `Token` so the user can use the struct of convert it to a v3 or v4 string ([thesimplekid]).
- cdk(wallet): Publicly export `MultiMintWallet` ([thesimplekid]).
- cdk(cdk-database/mint): Get `pending` and `spent` `proofs` by `ys` or `secrets` instead of a single proofs ([thesimplekid]).
- cdk(cdk-database/mint): Change `add_blind_signature` to `add_blind_signatures` ([thesimplekid]).
- cdk(cdk-database/mint): Rename `add_active_keyset` to `set_active_keyset` ([thesimplekid]).
- cdk(cdk-database/wallet): Change `get_proofs` to return `Vec<ProofInfo>` instead of `Option<Vec<ProofInfo>>` ([thesimplekid]).
- cdk-cli: Receive will add wallet when receiving if mint is unknown ([thesimplekid]).
- cdk(cdk-database/mint): Rename `get_blinded_signatures` to `get_blind_signatures` ([thesimplekid]).
- cdk(cdk-database/mint): Rename `get_blinded_signatures_for_keyset` to `get_blind_signatures_for_keyset` ([thesimplekid]).
- cdk(mint): Typo rename `total_redeame` to `total_redeemed` ([vnprc]).
- cdk(mint): Refactored `MintKeySet::generate_from_xpriv` and `MintKeySet::generate_from_seed` methods to accept max_order, currency_unit, and derivation_path parameters directly ([vnprc]).
- cdk(wallet): Return WalletKey for UnknownWallet error ([davidcaseria]).
- cdk(cdk-lightning): `CreateInvoiceResponse` added expiry time to better support backends where it cannot be set ([thesimplekid]).
- cdk(cdk-lightning): Use `Amount` type instead of `u64` ([thesimplekid]).
- cdk(cdk-lightning): `CreateInvoice` requires unit argument ([thesimplekid]).
- cdk(cdk/multi_mint_wallet): `get_balances` returns a `BTreeMap` instead of `HashMap` ([thesimplekid]).

### Added
- cdk(NUT-11): Add `Copy` on `SigFlag` ([thesimplekid]).
- cdk(wallet): Add `fn send_proofs` that marks proofs as `reserved` and creates token ([thesimplekid]).
- cdk(wallet): Add `fn melt_proofs` that uses specific proofs for `melt` instead of selecting ([thesimplekid]).
- cdk-cli(receive): Add support for signing keys to be nostr nsec encoded ([thesimplekid]).
- cdk-fake-wallet: Add Fake wallet for testing ([thesimplekid]).
- cdk(cdk-database/mint): Add `add_proofs`, `get_proofs_by_ys`, `get_proofs_states`, and `update_proofs_states` ([thesimplekid]).
- cdk(cdk-database/mint): Add `get_blinded_signatures_for_keyset` to get all blind signatures for a `keyset_id` ([thesimplekid]).
- cdk(mint): Add `total_issued` and `total_redeamed` ([thesimplekid]).
- cdk(cdk-database/mint) Add `get_proofs_by_keyset_id` ([thesimplekid]).
- cdk(wallet/mint): Add `mint_icon_url` ([cjbeery24]).
- cdk: Add `MintUrl` that sanitizes mint url by removing trailing `/` ([cjbeery24]).
- cdk(cdk-database/mint): Add `update_proofs` that both adds new `ProofInfo`s to the db and deletes ([davidcaseria]).
- cdk(cdk-database/mint): Add `set_pending_proofs`, `reserve_proofs`, and `set_unspent_proofs` ([davidcaseria]).
### Fixed
- cdk(mint): `SIG_ALL` is not allowed in `melt` ([thesimplekid]).
- cdk(mint): On `swap` verify correct number of sigs on outputs when `SigAll` ([thesimplekid]).
- cdk(mint): Use amount in payment_quote response from ln backend ([thesimplekid]).
- cdk(mint): Create new keysets for added supported units ([thesimplekid]).
- cdk(mint): If there is an error in swap proofs should be reset to unspent ([thesimplekid]).
### Removed
- cdk(wallet): Remove unused argument `SplitTarget` on `melt` ([thesimplekid]).
- cdk(cdk-database/mint): Remove `get_spent_proofs`, `get_spent_proofs_by_ys`,`get_pending_proofs`, `get_pending_proofs_by_ys`, and `remove_pending_proofs` ([thesimplekid]).
- cdk: Remove `UncheckedUrl` in favor of `MintUrl` ([cjbeery24]).
- cdk(cdk-database/mint): Remove `set_proof_state`, `remove_proofs` and `add_proofs` ([davidcaseria]).
## [v0.2.0](https://github.com/cashubtc/cdk/releases/tag/v0.2.0)
### Summary
This release introduces TokenV4, which uses CBOR encoding as the default token format. It also includes fee support for both wallet and mint operations.
When sending, the sender can choose to include the necessary fee to ensure that the receiver can redeem the full sent amount. If this is not done, the receiver will be responsible for the fee.
Additionally, this release introduces a Mint binary cdk-mintd that uses the cdk-axum crate as a web server to create a full Cashu mint. When paired with a Lightning backend, currently implemented as Core Lightning, it is included in this release as cdk-cln.
### Changed
- cdk(wallet): `wallet:receive` will not claim `proofs` from a mint other than the wallet's mint ([thesimplekid]).
- cdk(NUT00): `Token` is changed from a `struct` to `enum` of either `TokenV4` or `Tokenv3` ([thesimplekid]).
- cdk(NUT00): Rename `MintProofs` to `TokenV3Token` ([thesimplekid]).
- cdk(wallet): Additional arguments in `send` `send_kind` and `include_fees` for control of how to handle fees in a send ([thesimplekid]).
- cdk(wallet): Additional arguments in `create_swap` `include_fees` for control of if fees to redeem the send proofs are included in send amount ([thesimplekid]).

### Added
- cdk: TokenV4 CBOR ([davidcaseria]/[thesimplekid]).
- cdk(wallet): `wallet::receive_proof` functions to claim specific proofs instead of encoded token ([thesimplekid]).
- cdk-cli: Flag on `send` to print v3 token, default is v4 ([thesimplekid]).
- cdk: `MintLightning` trait ([thesimplekid]).
- cdk-mintd: Mint binary ([thesimplekid]).
- cdk-cln: cln backend for mint ([thesimplekid]).
- cdk-axum: Mint axum server ([thesimplekid]).
- cdk: NUT06 `MintInfo` and `NUTs` builder ([thesimplekid]).
- cdk: NUT00 `PreMintSecret` added Keyset id ([thesimplekid]).
- cdk: NUT02 Support fees ([thesimplekid]).
### Fixed
- cdk: NUT06 deserialize `MintInfo` ([thesimplekid]).
## [v0.1.1](https://github.com/cashubtc/cdk/releases/tag/v0.1.1)
### Changed
- cdk(wallet): `wallet::total_pending_balance` does not include reserved proofs ([thesimplekid]).

### Added
- cdk(wallet): Added get reserved proofs ([thesimplekid]).
<!-- Contributors -->
[thesimplekid]: https://github.com/thesimplekid
[davidcaseria]: https://github.com/davidcaseria
[vnprc]: https://github.com/vnprc
[cjbeery24]: https://github.com/cjbeery24
[callebtc]: https://github.com/callebtc
[ok300]: https://github.com/ok300
[lollerfirst]: https://github.com/lollerfirst
[prusnak]: https://github.com/prusnak
[mubarak23]: https://github.com/mubarak23
[crodas]: https://github.com/crodas
[tdelabro]: https://github.com/tdelabro
[daywalker90]: https://github.com/daywalker90
[nodlAndHodl]: https://github.com/nodlAndHodl
[benthecarman]: https://github.com/benthecarman
[Darrell]: https://github.com/Darrellbor
[asmo]: https://github.com/asmogo
[gudnuf]: https://github.com/gudnuf
[codingpeanut157]: https://github.com/codingpeanut157
[erik]: https://github.com/swedishfrenchpress
[SatsAndSports]: https://github.com/SatsAndSports
[stefanbitcr]: https://github.com/stefanbitcr
[0xEgao]: https://github.com/0xEgao
[a1denvalu3]: https://github.com/a1denvalu3
[gandlafbtc]: https://github.com/gandlafbtc
[4xvgal]: https://github.com/4xvgal
[Forte11Cuba]: https://github.com/Forte11Cuba
[TheMhv]: https://github.com/TheMhv
[ritoban23]: https://github.com/ritoban23
[lescuer97]: https://github.com/lescuer97
[robwoodgate]: https://github.com/robwoodgate
[GEET3001]: https://github.com/GEET3001
[Dario]: https://github.com/zeugmaster
[d4rp4t]: https://github.com/d4rp4t
[orangeshyguy21]: https://github.com/orangeshyguy21
[j-kon]: https://github.com/j-kon
[kcres001]: https://github.com/kcres001
[Arthur031221]: https://github.com/Arthur031221
[amartya1523]: https://github.com/amartya1523
[lorenzolfm]: https://github.com/lorenzolfm
[cloudsupper]: https://github.com/cloudsupper
