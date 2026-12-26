# CDK Python

Python language bindings for the [Cashu Development Kit (CDK)](https://github.com/cashubtc/cdk).

## About

CDK Python provides UniFFI-generated Python bindings for the Cashu Development
Kit, enabling developers to build Cashu ecash applications in Python with access
to CDK's wallet functionality.

The native library is bundled inside the wheel and loaded with `ctypes`, so
there is no compiler and no build step at install time.

## Features

- **Complete Wallet Operations**: Create, configure, and manage Cashu wallets
- **Mint & Melt**: Request quotes and perform minting and melting operations
- **Token Management**: Send and receive Cashu tokens
- **Proof Handling**: Track proof states and manage transactions
- **BIP39 Support**: Mnemonic generation and management
- **Rate Limiting**: Client-side pacing of mint traffic
- **Subscriptions**: Real-time updates via NUT-17

## Installation

```bash
pip install cdk-python
```

Wheels are also attached to each
[cdk-python release](https://github.com/cashubtc/cdk-python/releases) if you
would rather download one directly:

```bash
pip install cdk_python-<version>-py3-none-<platform>.whl
```

Each release carries a `checksums.sha256` asset to verify the download against.

### Requirements

- Python 3.10 or higher
- Supported platforms:
  - Linux (x86_64, ARM64) — `manylinux_2_28`, so glibc 2.28 or newer
  - macOS — Apple Silicon on 11 or newer, Intel on 10.12 or newer

Windows wheels are not built for now.

One wheel covers every supported Python version: the native library is loaded
through `ctypes` rather than the CPython ABI, so every wheel is tagged
`py3-none-<platform>`.

## Quick Start

```python
import asyncio

import cdk


async def main():
    wallet = cdk.Wallet(
        mint_url="https://testnut.cashudevkit.org",
        unit=cdk.CurrencyUnit.SAT(),
        mnemonic=cdk.generate_mnemonic(),
        store=cdk.sqlite_in_memory_wallet_store(),
        config=cdk.WalletConfig(target_proof_count=3),
    )

    mint_info = await wallet.fetch_mint_info()
    print(f"Mint: {mint_info.name if mint_info else 'unknown'}")

    quote = await wallet.mint_quote(
        cdk.PaymentMethod.BOLT11(),
        cdk.Amount(value=100),
        "Test deposit",
        None,
    )
    print(f"Pay this invoice: {quote.request}")

    balance = await wallet.total_balance()
    print(f"Balance: {balance.value} sats")


asyncio.run(main())
```

## Examples

Runnable versions of these live in [`examples/`](examples/).

### Creating a Wallet with SQLite

```python
import cdk

wallet = cdk.Wallet(
    mint_url="https://testnut.cashudevkit.org",
    unit=cdk.CurrencyUnit.SAT(),
    mnemonic=cdk.generate_mnemonic(),
    store=cdk.sqlite_wallet_store("/path/to/wallet.db"),
    config=cdk.WalletConfig(target_proof_count=3),
)
```

Pass `cdk.sqlite_in_memory_wallet_store()` as the store for an ephemeral wallet.
A wallet database can also be opened on its own, with
`cdk.WalletDbBackend.SQLITE_IN_MEMORY()` for an ephemeral one:

```python
db = cdk.create_wallet_db(cdk.WalletDbBackend.SQLITE(path="/path/to/wallet.db"))
```

### Minting

```python
quote = await wallet.mint_quote(
    cdk.PaymentMethod.BOLT11(),
    cdk.Amount(value=100),
    "Deposit",
    None,
)

# Pay quote.request, then issue the proofs.
proofs = await wallet.mint(quote.id, cdk.SplitTarget.NONE(), None)
print(f"Minted {len(proofs)} proofs")
```

### Sending and Receiving Tokens

Sending is two-phase: prepare, inspect the fee, then confirm. Note that
`SendOptions` and `ReceiveOptions` have no default values, so every field must
be given.

```python
prepared = await wallet.prepare_send(
    cdk.Amount(value=50),
    cdk.SendOptions(
        memo=cdk.SendMemo(memo="Payment for coffee", include_memo=True),
        conditions=None,
        amount_split_target=cdk.SplitTarget.NONE(),
        send_kind=cdk.SendKind.ONLINE_EXACT(),
        include_fee=False,
        use_p2bk=False,
        max_proofs=None,
        metadata={},
        p2pk_signing_keys=[],
        p2pk_locked_proof_send_mode=cdk.P2pkLockedProofSendMode.SWAP,
    ),
)
print(f"Sending {prepared.amount().value} sats, fee {prepared.fee().value} sats")

token = await prepared.confirm("Payment for coffee")
print(f"Token: {token.encode()}")
```

```python
received = await wallet.receive(
    cdk.Token.decode(encoded_token),
    cdk.ReceiveOptions(
        amount_split_target=cdk.SplitTarget.NONE(),
        p2pk_signing_keys=[],
        preimages=[],
        metadata={},
    ),
)
print(f"Received: {received.value} sats")
```

A prepared send that is not confirmed should be released with
`await prepared.cancel()`.

### Inspecting a Token

All `Token` methods are synchronous.

```python
token = cdk.Token.decode(encoded_token)

print(token.mint_url().url)
print(token.value().value)
print(token.memo())
print(token.unit())

for proof in token.proofs_simple():
    print(proof.amount.value, proof.keyset_id)
```

### Melt Quote (Lightning Payment)

Melting is two-phase in the same way as sending.

```python
melt_quote = await wallet.melt_quote(
    cdk.PaymentMethod.BOLT11(),
    "lnbc...",
    None,
    None,
)

prepared = await wallet.prepare_melt(melt_quote.id)
print(f"Amount {prepared.amount().value}, fee reserve {prepared.fee_reserve().value}")

finalized = await prepared.confirm()
print(f"Payment preimage: {finalized.preimage}")
print(f"Fee paid: {finalized.fee_paid.value} sats")
```

### Generating Mnemonics

```python
mnemonic = cdk.generate_mnemonic()
print(f"Mnemonic: {mnemonic}")

entropy = cdk.mnemonic_to_entropy(mnemonic)
```

A wallet is restored by passing an existing mnemonic to `cdk.Wallet(...)` and
then calling `await wallet.restore()`.

### Transaction History

```python
transactions = await wallet.list_transactions(None)
for tx in transactions:
    print(f"Amount: {tx.amount.value}, Timestamp: {tx.timestamp}")

incoming = await wallet.list_transactions(cdk.TransactionDirection.INCOMING)
outgoing = await wallet.list_transactions(cdk.TransactionDirection.OUTGOING)

tx = await wallet.get_transaction(transaction_id)
```

### Proof State Management

```python
unspent = await wallet.get_proofs_by_states([cdk.ProofState.UNSPENT])
pending = await wallet.get_proofs_by_states([cdk.ProofState.PENDING])
spent = await wallet.get_proofs_by_states([cdk.ProofState.SPENT])

print(f"Balance: {(await wallet.total_balance()).value} sats")
print(f"Pending: {(await wallet.total_pending_balance()).value} sats")
print(f"Reserved: {(await wallet.total_reserved_balance()).value} sats")
```

### Rate Limiting

Wallets pace their mint traffic by default.

```python
wallet = cdk.Wallet(
    mint_url="https://testnut.cashudevkit.org",
    unit=cdk.CurrencyUnit.SAT(),
    mnemonic=cdk.generate_mnemonic(),
    store=cdk.sqlite_in_memory_wallet_store(),
    config=cdk.WalletConfig(
        target_proof_count=None,
        rate_limit=cdk.RateLimit.CUSTOM(capacity=5, refill_per_minute=30),
    ),
)

wallet.set_rate_limit(cdk.RateLimit.DISABLED())
print(wallet.is_rate_limited())
```

## Development

These bindings are developed in the
[cdk monorepo](https://github.com/cashubtc/cdk) under `bindings/python/`, which
is the source of truth; this repository receives them on each release.

### Building from Source

This repository carries release artifacts only, so there is no Rust crate here to
build. Every build runs from a monorepo checkout.

Requirements:

- Rust 1.85.0 or higher. Unlike Dart, Go and Kotlin, this binding builds with
  plain `cargo`, so Nix is optional
- Python 3.10 or higher
- just (command runner)

```bash
git clone https://github.com/cashubtc/cdk.git
cd cdk

# Build the wheel for your platform
just binding-python

# Install it and run the test suite
just test-python
```

`just binding-python` builds the `cdk-ffi-python` crate in release mode, runs
`uniffi-bindgen` to generate `src/cdk/cdk_ffi.py`, copies the native library in
beside it, and produces a wheel in `dist/`. The generated module and the library
are build artifacts and are not checked in.

If you would rather have the toolchain pinned for you, the `ffi` dev shell
supplies Rust, Python and the `build` and `wheel` packages:

```bash
nix develop .#ffi --command just test-python
```

The release builds the same crate the same way, differing only in the profile:
`cargo build --locked --profile release-ffi -p cdk-ffi-python` against the root
`Cargo.lock`, once per target platform.

Note that `uniffi` names the library it loads after the `cdk-ffi` namespace
rather than the wrapper crate, so the built `libcdk_ffi_python.*` is renamed to
`libcdk_ffi.*` when it is copied into the package.

### Running Tests

```bash
# Run all tests
pytest

# Run a specific test file
pytest tests/test_wallet.py

# Run with verbose output
pytest -v
```

The mint-backed tests are skipped unless a mint is configured:

```bash
CDK_PYTHON_TEST_MINT_URL=https://testnut.cashudevkit.org pytest
```

`CDK_PYTHON_MINT_SETTLEMENT_DELAY_SECONDS` controls how long those tests wait
for the mint to settle a quote (default 3).

### Running Examples

```bash
python examples/wallet_setup.py

CDK_PYTHON_TEST_MINT_URL=https://testnut.cashudevkit.org \
    python examples/mint_and_send.py
```

See [`examples/README.md`](examples/README.md) for what each one covers.

### Publishing

Releases are driven from the cdk monorepo by the **FFI - Python Bindings**
workflow (`.github/workflows/python-publish.yml`). It builds the wheels from the
monorepo while syncing this tree onto a `release/<tag>` branch of the downstream
repository, then commits the artifacts and pushes that branch, uploads to PyPI,
creates the GitHub release, and finally squash-merges the branch and deletes it.
The upload comes before the release on purpose, matching the Kotlin workflow: if
it fails, no release is cut and the branch stays in place so the run can be
retried.

A retry rebuilds the wheels, and `python -m build` stamps every zip entry with
its source file's mtime, so identical content yields a different digest. The
registry keeps the first upload, so a retry recovers those bytes from the
registry and checks each download against the sha256 the registry advertises.
Only wheels the run built and verified itself are uploaded, so the downstream
release is never an input to what reaches a registry.

The `publish_target` input decides where the wheels go: `none` builds and
attaches them without touching a registry, `test-pypi` uploads to TestPyPI,
`pypi` uploads to PyPI, and `auto` resolves from the release tag: `pypi` for a
stable tag and for a versioned pre-release, `none` for a nightly. A tag
carrying SemVer build metadata (`v0.17.0+build`) can only be released with
`none`, because the version it derives keeps the metadata as a PEP 440 local
label and both registries reject those. An alpha, beta or rc tag becomes a PEP
440 pre-release (`0.17.0rc1`), which pip installs only when asked with `--pre`,
so it reaches the people testing it without moving the default version. `just
ffi-release-all`, `just ffi-release-python` and a manual dispatch with `auto`
all land on the same target for the same tag. The nightly workflow leaves it at
`none`.

A `test-pypi` run is a rehearsal, so it ends at the upload: no release, no
squash-merge, and the `release/<tag>` branch it pushed is deleted. The tag
stays free for the `pypi` run, which then describes its own upload instead of
adopting the rehearsal's release assets. `none` still cuts the release and
merges it, because a release whose wheels come from the assets is the purpose
of that target.

The tag decides the GitHub release marking too. A stable tag becomes a full
release on `cdk-python`; an alpha, beta, rc or nightly tag is marked as a
pre-release, so GitHub never shows it as Latest. The `prerelease` input only
forces the mark on, it cannot clear one the tag earned.

The following secrets and variables must be configured in the **CDK monorepo**
repository settings (Settings → Secrets and variables → Actions).

#### Secrets

| Name | Purpose |
|---|---|
| `FFI_DEPLOY_KEY` | Personal access token (PAT) with `repo` scope on the FFI target repos. Used to clone, push, and create releases. Shared across all FFI publish workflows. |
| `PYPI_TOKEN` | PyPI API token authorized to publish the `cdk-python` project. Required when `publish_target` is `pypi`. |
| `TEST_PYPI_TOKEN` | The same for TestPyPI, a separate account with its own tokens. Required when `publish_target` is `test-pypi`. |

#### How to create the PAT

1. Go to **GitHub → Settings → Developer settings → Personal access tokens → Fine-grained tokens**.
2. Create a token scoped to the FFI target repositories with **Contents** (read/write) and **Metadata** (read) permissions.
3. Add it as a repository secret named `FFI_DEPLOY_KEY` in the monorepo.

`FFI_DEPLOY_KEY` is used both as a git credential and as `GH_TOKEN`, so it needs
enough scope to push the `release/<tag>` branch, squash-merge it into the
default branch and delete it, and to run `gh release create`, which creates the
tag and uploads the wheels and `checksums.sha256` as assets.

#### How to create the registry tokens

pypi.org and test.pypi.org are separate accounts with separate token stores, so
a token issued on one is rejected by the other.

1. On [pypi.org](https://pypi.org), go to **Account settings → API tokens** and add a token scoped to the `cdk-python` project.
2. Add it as a repository secret named `PYPI_TOKEN` in the monorepo.
3. Repeat on [test.pypi.org](https://test.pypi.org) and add that token as `TEST_PYPI_TOKEN`.

The upload authenticates with these API tokens rather than trusted publishing.
The workflow grants no `id-token: write`, so there is no OIDC publisher to
configure on either registry.

The token the selected target needs is required. The workflow checks it while
resolving the version, before a release branch is pushed or a wheel is built,
and fails the run when it is missing: finishing would tag a `cdk-python`
release, merge it and delete the retry branch for a version the registry never
received. A release without a registry upload is `publish_target` `none`.

#### Variables

| Name | Purpose | Example |
|---|---|---|
| `CDK_PYTHON_REPO` | Owner/repo of the target Python package repository. | `cashubtc/cdk-python` |

Set this under **Settings → Secrets and variables → Actions → Variables**.

## Project Structure

```
cdk-python/
├── src/
│   └── cdk/                # Python package (generated bindings + native lib)
├── tests/                  # pytest suite
├── examples/               # Runnable examples
├── pyproject.toml          # Package configuration
├── setup.py                # Platform wheel configuration
├── pytest.ini              # Test configuration
├── requirements-dev.txt    # Development dependencies
├── LICENSE.md              # Dual Apache-2.0 / MIT notice
├── LICENSE-APACHE
└── LICENSE-MIT
```

This tree is generated from `bindings/python/` in the cdk monorepo on every
release and replaces the repository contents wholesale, so edits made here are
overwritten. Report issues and send patches against the monorepo.

There is no `rust/` here and nothing in this repository is buildable. Install
from PyPI or from the release assets; to change anything, build from the
monorepo as described above.

## Documentation

- [CDK Documentation](https://docs.cashu.space)
- [Cashu Protocol](https://github.com/cashubtc/nuts)
- [API Reference](https://docs.rs/cdk)

## Related Projects

- [CDK](https://github.com/cashubtc/cdk) - Rust core library
- [CDK Swift](https://github.com/cashubtc/cdk-swift) - Swift bindings
- [CDK Kotlin](https://github.com/cashubtc/cdk-kotlin) - Kotlin bindings
- [CDK Go](https://github.com/cashubtc/cdk-go) - Go bindings
- [CDK Dart](https://github.com/cashubtc/cdk-dart) - Dart bindings

## Contributing

Contributions are welcome. Because these bindings are generated from
`crates/cdk-ffi` in the cdk monorepo, changes to the API belong there rather
than in this repository.

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add some amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your
option.

## Support

- GitHub Issues: https://github.com/cashubtc/cdk/issues
- Discord: https://discord.gg/cashu
- Telegram: https://t.me/CashuBTC

## Acknowledgments

Built with [UniFFI](https://mozilla.github.io/uniffi-rs/) by Mozilla.
