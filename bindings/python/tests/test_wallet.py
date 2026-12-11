"""Wallet tests, ported from the Dart, Go, Kotlin and Swift binding suites."""

import asyncio

import pytest

import cdk


async def test_initial_balance_is_zero(wallet):
    assert (await wallet.total_balance()).value == 0
    assert (await wallet.total_pending_balance()).value == 0
    assert (await wallet.total_reserved_balance()).value == 0


def test_wallet_exposes_its_mint_url_and_unit(wallet, offline_mint_url):
    assert wallet.mint_url().url == offline_mint_url
    assert wallet.unit() == cdk.CurrencyUnit.SAT()


async def test_file_backed_wallet_starts_empty(file_wallet):
    assert (await file_wallet.total_balance()).value == 0


async def test_in_memory_sqlite_concurrent_access(wallet):
    balances = await asyncio.gather(*(wallet.total_balance() for _ in range(64)))

    assert len(balances) == 64
    assert all(balance.value == 0 for balance in balances)


async def test_transaction_history_starts_empty(wallet):
    assert await wallet.list_transactions(None) == []
    assert await wallet.list_transactions(cdk.TransactionDirection.INCOMING) == []
    assert await wallet.list_transactions(cdk.TransactionDirection.OUTGOING) == []


async def test_no_pending_sends_on_a_fresh_wallet(wallet):
    assert await wallet.get_pending_sends() == []


def test_wallet_rejects_an_unreachable_store(offline_mint_url):
    with pytest.raises(cdk.FfiError.Database):
        cdk.Wallet(
            mint_url=offline_mint_url,
            unit=cdk.CurrencyUnit.SAT(),
            mnemonic=cdk.generate_mnemonic(),
            store=cdk.sqlite_wallet_store("/nonexistent-directory/wallet.db"),
            config=cdk.WalletConfig(target_proof_count=None),
        )


async def test_typed_errors_expose_structured_fields():
    db = cdk.WalletSqliteDatabase.new_in_memory()
    mint_url = cdk.MintUrl(url="https://mint.example.com")
    keyset_id = "00357f5c7c28549f"
    pubkey = "02a1633cafcc01ebfb6d78e39f687a1f0995c62fc95f51ead10a02ee0be551b5dc"

    await db.add_mint(mint_url=mint_url, mint_info=None)
    await db.add_mint_keysets(
        mint_url=mint_url,
        keysets=[
            cdk.KeySetInfo(
                id=keyset_id,
                unit=cdk.CurrencyUnit.SAT(),
                active=True,
                input_fee_ppk=0,
                final_expiry=None,
            )
        ],
    )
    await db.add_keys(
        keyset=cdk.KeySet(
            id=keyset_id,
            unit=cdk.CurrencyUnit.SAT(),
            active=True,
            input_fee_ppk=0,
            keys={1: pubkey},
            final_expiry=None,
        )
    )

    wallet = cdk.Wallet(
        mint_url=mint_url.url,
        unit=cdk.CurrencyUnit.SAT(),
        mnemonic=cdk.generate_mnemonic(),
        store=cdk.custom_wallet_store(db),
        config=cdk.WalletConfig(target_proof_count=None),
    )

    send_options = cdk.SendOptions(
        memo=None,
        conditions=None,
        amount_split_target=cdk.SplitTarget.NONE(),
        send_kind=cdk.SendKind.ONLINE_EXACT(),
        include_fee=False,
        use_p2bk=False,
        max_proofs=None,
        metadata={},
        p2pk_signing_keys=[],
        p2pk_locked_proof_send_mode=cdk.P2pkLockedProofSendMode.SWAP,
    )

    with pytest.raises(cdk.FfiError.InsufficientFunds) as exc_info:
        await wallet.prepare_send(cdk.Amount(value=100), send_options)

    assert exc_info.value.available == 0
    assert exc_info.value.needed == 100
    assert exc_info.value.error_message

    with pytest.raises(cdk.FfiError.InvalidToken) as token_exc:
        cdk.Token.decode("not-a-valid-token")
    assert token_exc.value.error_message

    with pytest.raises(cdk.FfiError.Parse) as parse_exc:
        cdk.mnemonic_to_entropy("not a valid mnemonic")
    assert parse_exc.value.target == "mnemonic"
    assert parse_exc.value.error_message
