"""Wallet database operations exposed through the Python FFI bindings."""

import asyncio
import json
import secrets
import uuid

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

    await wallet_db.add_mint(mint_url, None)
    keyset_info = cdk.KeySetInfo(
        id=keyset_id.hex,
        unit=cdk.CurrencyUnit.SAT(),
        active=True,
        input_fee_ppk=0,
        final_expiry=1900000000,
    )
    await wallet_db.add_mint_keysets(mint_url, [keyset_info])

    keyset = await wallet_db.get_keyset_by_id(keyset_id)
    assert keyset is not None
    assert keyset.id == keyset_id.hex
    assert keyset.final_expiry == 1900000000

    keysets = await wallet_db.get_mint_keysets(mint_url)
    assert keysets is not None and len(keysets) > 0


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
    await wallet_db.add_mint_keysets(mint_url, [keyset_info])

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


class RecordingDb(cdk.WalletDatabase):
    """Wallet database written in Python that delegates to a native one."""

    def __init__(self, native):
        self._native = native
        self.transitions = []

    def __getattribute__(self, name):
        own = ("transitions", "transition_proofs_state")
        if name.startswith("_") or name in own:
            return super().__getattribute__(name)
        return getattr(self._native, name)

    async def transition_proofs_state(self, ys, operation_id, _from, to):
        self.transitions.append((len(ys), operation_id, _from, to))
        return await self._native.transition_proofs_state(
            ys, operation_id, _from, to
        )


# The request limiter saves its state from a native thread, which has no event
# loop to run a Python method on. That does not matter here.
@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
async def test_custom_wallet_db_transitions_proof_states(wallet_db):
    # Nothing listens here: recovery only needs the store for this.
    mint_url = "http://127.0.0.1:1"
    keyset_id = "00deadbeef123456"
    c_hex = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
    operation_id = str(uuid.uuid4())

    # A created token of two proofs: one the send owns, one from its swap.
    proof_infos = []
    for owner in (operation_id, None):
        proof = cdk.Proof(
            amount=cdk.Amount(value=4),
            secret=secrets.token_hex(32),
            c=c_hex,
            keyset_id=keyset_id,
            witness=None,
            dleq=None,
            p2pk_e=None,
        )
        proof_infos.append(
            cdk.ProofInfo(
                proof=proof,
                y=cdk.PublicKey(hex=cdk.proof_y(proof)),
                mint_url=cdk.MintUrl(url=mint_url),
                state=cdk.ProofState.RESERVED,
                spending_condition=None,
                unit=cdk.CurrencyUnit.SAT(),
                used_by_operation=owner,
                created_by_operation=None,
            )
        )
    await wallet_db.update_proofs(proof_infos, [])
    proofs = [json.loads(cdk.encode_proof_info(info))["proof"] for info in proof_infos]
    await wallet_db.add_saga(
        json.dumps(
            {
                "id": operation_id,
                "kind": "send",
                "state": {"type": "send", "state": "token_created"},
                "amount": 8,
                "mint_url": mint_url,
                "unit": "sat",
                "quote_id": None,
                "created_at": 0,
                "updated_at": 0,
                "data": {
                    "kind": "send",
                    "data": {
                        "amount": 8,
                        "memo": None,
                        "counter_start": 0,
                        "counter_end": 1,
                        "token": None,
                        "proofs": proofs,
                    },
                },
                "version": 2,
            }
        )
    )

    db = RecordingDb(wallet_db)
    wallet = cdk.Wallet(
        mint_url=mint_url,
        unit=cdk.CurrencyUnit.SAT(),
        mnemonic=cdk.generate_mnemonic(),
        store=cdk.custom_wallet_store(db),
        config=cdk.WalletConfig(target_proof_count=None),
    )
    await wallet.recover_incomplete_sagas()

    owners = [owner for _, owner, _, _ in db.transitions]
    assert operation_id in owners
    assert None in owners
    assert all(count == 2 for count, _, _, _ in db.transitions)
    assert all(to == cdk.ProofState.PENDING_SPENT for _, _, _, to in db.transitions)
    stored = await wallet_db.get_proofs_by_ys([info.y for info in proof_infos])
    assert {info.used_by_operation for info in stored} == {operation_id, None}
    assert all(info.state == cdk.ProofState.PENDING_SPENT for info in stored)
