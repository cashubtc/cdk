"""Shared fixtures for the cdk binding tests.

Mirrors the fixtures the Dart, Go, Kotlin and Swift binding tests use, so the
same scenarios run the same way across every language.
"""

import os

import pytest

import cdk

OFFLINE_MINT_URL = "https://mint.example.com"

LIVE_MINT_URL = os.environ.get("CDK_PYTHON_TEST_MINT_URL")

SETTLEMENT_DELAY_SECONDS = int(
    os.environ.get("CDK_PYTHON_MINT_SETTLEMENT_DELAY_SECONDS") or "3"
)


def build_wallet(mint_url=OFFLINE_MINT_URL, config=None, store=None):
    """Build a wallet on `store`, by default a fresh in-memory SQLite store."""
    return cdk.Wallet(
        mint_url=mint_url,
        unit=cdk.CurrencyUnit.SAT(),
        mnemonic=cdk.generate_mnemonic(),
        store=store or cdk.sqlite_in_memory_wallet_store(),
        config=config or cdk.WalletConfig(target_proof_count=None),
    )


def build_repository(config=None):
    """Build a wallet repository on a fresh in-memory SQLite store."""
    if config is None:
        return cdk.WalletRepository(
            mnemonic=cdk.generate_mnemonic(),
            store=cdk.sqlite_in_memory_wallet_store(),
        )
    return cdk.WalletRepository.new_with_config(
        mnemonic=cdk.generate_mnemonic(),
        store=cdk.sqlite_in_memory_wallet_store(),
        config=config,
    )


@pytest.fixture
def offline_mint_url():
    return OFFLINE_MINT_URL


@pytest.fixture
def settlement_delay():
    return SETTLEMENT_DELAY_SECONDS


@pytest.fixture
def wallet():
    return build_wallet()


@pytest.fixture
def wallet_factory():
    return build_wallet


@pytest.fixture
def repository():
    return build_repository()


@pytest.fixture
def repository_factory():
    return build_repository


@pytest.fixture
def file_wallet(tmp_path):
    return build_wallet(store=cdk.sqlite_wallet_store(str(tmp_path / "wallet.db")))


@pytest.fixture
def live_mint_url():
    if not LIVE_MINT_URL:
        pytest.skip("Set CDK_PYTHON_TEST_MINT_URL to run live mint tests")
    return LIVE_MINT_URL


@pytest.fixture
def live_wallet(live_mint_url):
    return build_wallet(mint_url=live_mint_url)
