"""Offline NUT-18 / NUT-26 payment request tests through the cdk package."""

import base64
import hashlib
import json

import pytest

import cdk

# Public secp256k1 generator point; no receiving private key is passed to CDK.
PUBKEY = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
P2PK = "02" + PUBKEY
SECOND_P2PK = "02c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5"
RELAY = "wss://relay.example.com"


def make_params(**overrides):
    values = dict(
        amount=None,
        unit="sat",
        description=None,
        pubkeys=None,
        num_sigs=1,
        hash=None,
        preimage=None,
        transport="none",
        http_url=None,
        nostr_relays=None,
        mints=None,
        mint_preferred=None,
        supported_methods=[],
    )
    values.update(overrides)
    return cdk.CreateRequestParams(**values)


def roundtrip(request):
    encoded = request.to_string_encoded()
    for wire in (encoded, request.to_bech32_string()):
        decoded = cdk.decode_payment_request(wire)
        if wire.startswith("creqA"):
            assert decoded.to_string_encoded() == encoded
        # NUT-26 decoding adds relay tags extracted from the nprofile, so
        # compare request content rather than requiring identical wire bytes.
        assert [t.target for t in decoded.transports()] == [
            t.target for t in request.transports()
        ]
        assert decoded.amount() == request.amount()
        assert decoded.unit() == request.unit()
        assert decoded.supported_methods() == request.supported_methods()
        original_cbor = base64.urlsafe_b64decode(encoded[5:])
        decoded_cbor = base64.urlsafe_b64decode(decoded.to_string_encoded()[5:])
        if b"nut10" in original_cbor:
            assert (
                original_cbor.split(b"nut10", 1)[1]
                == decoded_cbor.split(b"nut10", 1)[1]
            )
        assert decoded.payment_id() == request.payment_id()
        assert decoded.mints() == request.mints()
        assert decoded.mint_preferred() == request.mint_preferred()
        assert decoded.description() == request.description()
        assert decoded.single_use() is True
    return base64.urlsafe_b64decode(encoded[5:])


@pytest.mark.parametrize("amount", [None, 42])
@pytest.mark.parametrize("preferred", [None, False, True])
async def test_explicit_nostr_payment_request(repository, amount, preferred):
    result = await repository.create_request(
        make_params(
            amount=amount,
            unit="msat",
            description="Receive coffee",
            payment_id="app/request/42",
            nostr_pubkey=PUBKEY,
            transport="nostr",
            nostr_relays=[RELAY],
            mints=["https://mint.example.com"],
            mint_preferred=preferred,
            pubkeys=[P2PK],
            supported_methods=[
                cdk.SupportedMethod(method="bolt11", fee=cdk.Amount(value=2))
            ],
        )
    )
    req = result.payment_request
    assert result.nostr_wait_info is None
    assert req.payment_id() == "app/request/42"
    assert (req.amount().value if req.amount() else None) == amount
    assert req.unit() == cdk.CurrencyUnit.MSAT()
    assert req.description() == "Receive coffee"
    assert req.mints() == ["https://mint.example.com"]
    assert req.mint_preferred() == preferred
    assert req.supported_methods()[0].fee.value == 2
    transport = req.transports()[0]
    assert transport.target.startswith("nprofile1")
    assert transport.tags == [["n", "17"]]
    # Inspect the encoded CBOR bytes as well as the exported getters.
    wire = roundtrip(req)
    assert b"P2PK" in wire and P2PK.encode() in wire
    assert b"nut10" in wire


async def test_explicit_nostr_destination_is_deterministic_without_id(repository):
    explicit = make_params(
        transport="nostr", nostr_pubkey=PUBKEY, nostr_relays=[RELAY]
    )
    one = await repository.create_request(explicit)
    two = await repository.create_request(explicit)
    assert (
        one.payment_request.to_string_encoded()
        == two.payment_request.to_string_encoded()
    )
    assert one.payment_request.payment_id() is None


async def test_ephemeral_nostr_payment_request(repository):
    ephemeral = await repository.create_request(
        make_params(transport="nostr", nostr_relays=[RELAY])
    )
    assert ephemeral.nostr_wait_info is not None
    assert ephemeral.nostr_wait_info.relays() == [RELAY]
    assert len(ephemeral.nostr_wait_info.pubkey()) == 64
    roundtrip(ephemeral.payment_request)


@pytest.mark.parametrize("transport", ["none", "http"])
async def test_htlc_payment_request_transports(repository, transport):
    result = await repository.create_request(
        make_params(
            transport=transport,
            http_url="https://receiver.example.com/pay",
            hash="ab" * 32,
        )
    )
    assert result.nostr_wait_info is None
    assert result.payment_request.mints() == []
    wire = roundtrip(result.payment_request)
    assert b"HTLC" in wire and ("ab" * 32).encode() in wire
    targets = result.payment_request.transports()
    assert len(targets) == (1 if transport == "http" else 0)
    if targets:
        assert targets[0].target == "https://receiver.example.com/pay"


async def test_preimage_payment_request(repository):
    result = await repository.create_request(
        make_params(preimage="00" * 32, pubkeys=[P2PK])
    )
    wire = roundtrip(result.payment_request)
    assert b"HTLC" in wire
    assert hashlib.sha256(bytes(32)).hexdigest().encode() in wire


async def test_multisig_payment_request(repository):
    result = await repository.create_request(
        make_params(pubkeys=[P2PK, SECOND_P2PK], num_sigs=2)
    )
    wire = roundtrip(result.payment_request)
    assert P2PK.encode() in wire and SECOND_P2PK.encode() in wire
    assert b"n_sigs\x612" in wire


async def test_invalid_spending_key_propagates_ffi_error(repository):
    with pytest.raises(cdk.FfiError):
        await repository.create_request(make_params(pubkeys=["invalid"]))


async def test_nutroot_payment_request(repository):
    # The optional new field may be omitted, or supplied through both encodings.
    option = {"k": P2PK}
    result = await repository.create_request(make_params(nutroot=json.dumps(option)))
    roundtrip(result.payment_request)
    for wire in (
        result.payment_request.to_string_encoded(),
        result.payment_request.to_bech32_string(),
    ):
        assert json.loads(cdk.decode_payment_request(wire).nutroot_option()) == option

    result = await repository.create_request(
        make_params(
            transport="nostr",
            nostr_relays=[RELAY],
            nutroot=json.dumps(option),
        )
    )
    wait = result.nostr_wait_info.with_receive_options(
        cdk.ReceiveOptions(
            amount_split_target=cdk.SplitTarget.NONE(),
            p2pk_signing_keys=[],
            preimages=[],
            metadata={},
            v3_min_refund_horizon=None,
            payment_request_lock=json.dumps({"nutroot": {"k": SECOND_P2PK}}),
            v3_script_path=False,
        )
    )
    assert json.loads(wait.nutroot_option()) == option
    assert hasattr(repository, "wait_for_nostr_payment")
