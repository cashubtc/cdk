"""Wallet database operations exposed through the Python FFI bindings."""

import asyncio
import json
import secrets

import pytest

import cdk


@pytest.fixture
def wallet_db(tmp_path):
    backend = cdk.WalletDbBackend.SQLITE(path=str(tmp_path / "wallet.db"))
    return cdk.create_wallet_db(backend)


async def test_wallet_db_creation(wallet_db):
    mint_quotes = await wallet_db.get_mint_quotes()
    assert isinstance(mint_quotes, list)


async def test_wallet_db_mint_management(wallet_db):
    mint_url = cdk.MintUrl(url="https://testmint.example.com")

    await wallet_db.add_mint(mint_url, None)
    await wallet_db.get_mint(mint_url)

    await wallet_db.remove_mint(mint_url)
    assert await wallet_db.get_mint(mint_url) is None


async def test_wallet_db_keyset_management(wallet_db):
    mint_url = cdk.MintUrl(url="https://testmint.example.com")
    keyset_id = cdk.Id(hex="004146bdf4a9afab")
    unlisted_id = cdk.Id(hex="00916bbf7ef91a36")

    await wallet_db.add_mint(mint_url, None)
    keyset_info = cdk.KeySetInfo(
        id=keyset_id.hex,
        unit=cdk.CurrencyUnit.SAT(),
        active=True,
        input_fee_ppk=0,
        final_expiry=1900000000,
    )
    unlisted_info = cdk.KeySetInfo(
        id=unlisted_id.hex,
        unit=cdk.CurrencyUnit.SAT(),
        active=False,
        input_fee_ppk=0,
        final_expiry=None,
    )
    await wallet_db.add_mint_keysets(
        mint_url,
        [
            cdk.WalletKeySetInfo(keyset=keyset_info),
            cdk.WalletKeySetInfo(keyset=unlisted_info, unlisted_at=1800000000),
        ],
    )

    keyset = await wallet_db.get_keyset_by_id(keyset_id)
    assert keyset is not None
    assert keyset.keyset.id == keyset_id.hex
    assert keyset.keyset.final_expiry == 1900000000
    assert keyset.unlisted_at is None

    unlisted = await wallet_db.get_keyset_by_id(unlisted_id)
    assert unlisted is not None
    assert unlisted.unlisted_at == 1800000000

    keysets = await wallet_db.get_mint_keysets(mint_url)
    assert keysets is not None
    assert {entry.keyset.id: entry.unlisted_at for entry in keysets} == {
        keyset_id.hex: None,
        unlisted_id.hex: 1800000000,
    }


async def test_wallet_db_keyset_counter(wallet_db):
    mint_url = cdk.MintUrl(url="https://testmint.example.com")
    keyset_id = cdk.Id(hex="004146bdf4a9afab")

    await wallet_db.add_mint(mint_url, None)
    keyset_info = cdk.KeySetInfo(
        id=keyset_id.hex,
        unit=cdk.CurrencyUnit.SAT(),
        active=True,
        input_fee_ppk=0,
        final_expiry=None,
    )
    await wallet_db.add_mint_keysets(
        mint_url, [cdk.WalletKeySetInfo(keyset=keyset_info)]
    )

    assert await wallet_db.increment_keyset_counter(keyset_id, 1) == 1
    assert await wallet_db.increment_keyset_counter(keyset_id, 5) == 6
    assert await wallet_db.increment_keyset_counter(keyset_id, 0) == 6

    assert await wallet_db.advance_keyset_counter(keyset_id, 4) == 6
    assert await wallet_db.advance_keyset_counter(keyset_id, 20) == 20
    advanced = await asyncio.gather(
        *(wallet_db.advance_keyset_counter(keyset_id, 50) for _ in range(8))
    )
    assert advanced == [50] * 8, advanced
    assert await wallet_db.increment_keyset_counter(keyset_id, 0) == 50


async def test_wallet_db_derivation_counter(wallet_db):
    assert await wallet_db.increment_derivation_counter("nut20_quote", 1) == 1
    assert await wallet_db.increment_derivation_counter("nut20_quote", 5) == 6
    assert await wallet_db.increment_derivation_counter("nut20_quote", 0) == 6
    assert await wallet_db.increment_derivation_counter("p2pk", 2) == 2

    indexes = await asyncio.gather(
        *(wallet_db.reserve_derivation_index("p2pk", 6) for _ in range(8))
    )
    assert sorted(indexes) == list(range(6, 14)), indexes
    assert await wallet_db.reserve_derivation_index("p2pk", 6) == 14


async def test_wallet_db_quotes(wallet_db):
    mint_url = cdk.MintUrl(url="https://testmint.example.com")
    await wallet_db.add_mint(mint_url, None)

    mint_quotes = await wallet_db.get_mint_quotes()
    assert isinstance(mint_quotes, list)

    melt_quotes = await wallet_db.get_melt_quotes()
    assert isinstance(melt_quotes, list)


async def test_wallet_db_proofs_by_ys_empty_errors(wallet_db):
    with pytest.raises(Exception, match="Empty IN clause"):
        await wallet_db.get_proofs_by_ys([])


async def test_wallet_db_proofs_by_ys(wallet_db):
    mint_url = "https://example.com"
    keyset_id = "00deadbeef123456"
    # secp256k1 generator point G
    c_hex = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"

    proof_infos = []
    expected_ys = []

    for _ in range(3):
        random_hex = secrets.token_hex(32)
        secret_str = json.dumps(["P2PK", {"nonce": random_hex, "data": random_hex}])

        proof = cdk.Proof(
            amount=cdk.Amount(value=64),
            secret=secret_str,
            c=c_hex,
            keyset_id=keyset_id,
            witness=None,
            dleq=None,
            p2pk_e=None,
        )

        y = cdk.PublicKey(hex=cdk.proof_y(proof))
        proof_infos.append(
            cdk.ProofInfo(
                proof=proof,
                y=y,
                mint_url=cdk.MintUrl(url=mint_url),
                state=cdk.ProofState.UNSPENT,
                spending_condition=None,
                unit=cdk.CurrencyUnit.SAT(),
                used_by_operation=None,
                created_by_operation=None,
            )
        )
        expected_ys.append(y)

    await wallet_db.update_proofs(proof_infos, [])

    retrieved = await wallet_db.get_proofs_by_ys(expected_ys)
    assert len(retrieved) == 3

    subset = await wallet_db.get_proofs_by_ys([expected_ys[0]])
    assert len(subset) == 1
    assert subset[0].y.hex == expected_ys[0].hex
