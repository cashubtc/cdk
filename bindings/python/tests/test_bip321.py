"""Offline BIP 321 URI tests through the cdk package."""

import pytest

import cdk

CREQ = (
    "CREQB1QYQQWER9D4HNZV3NQGQQSQQQQQQQQQQRAQPSQQGQQSQQZQG9QQVXSAR5WPEN5TE0D45"
    "KUAPWV4UXZMTSD3JJUCM0D5RQQRJRDANXVET9YPCXZ7TDV4H8GXHR3TQ"
)


async def test_custom_query_params_roundtrip():
    note = cdk.Bip321QueryParam(key="X-Note", value="Aa b+c")
    uri = cdk.create_bip321_uri_with_params(
        cdk.Bip321UriParams(
            creq=CREQ, ark_address="tark1test", amount_sats=330, query_params=[note]
        )
    )
    assert uri == (
        f"BITCOIN:?AMOUNT=0.0000033&CREQ={CREQ}&ARK=TARK1TEST&X-NOTE=Aa%20b%2Bc"
    )

    parsed = await cdk.parse_bip321_payment_instruction(uri, cdk.BitcoinNetwork.BITCOIN)
    assert [(p.key, p.value) for p in parsed.query_params] == [
        ("ark", "TARK1TEST"),
        ("x-note", "Aa b+c"),
    ]


def test_reserved_query_key_propagates_ffi_error():
    params = cdk.Bip321UriParams(
        query_params=[cdk.Bip321QueryParam(key="amount", value="1")]
    )
    with pytest.raises(cdk.FfiError):
        cdk.create_bip321_uri_with_params(params)


@pytest.mark.parametrize("key", ["req-foo", "req%2Dfoo"])
async def test_unknown_required_param_is_rejected(key):
    with pytest.raises(cdk.FfiError):
        await cdk.parse_bip321_payment_instruction(
            f"bitcoin:?creq={CREQ}&{key}=1", cdk.BitcoinNetwork.BITCOIN
        )
