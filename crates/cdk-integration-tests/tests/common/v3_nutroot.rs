//! End-to-end v3 (nutroot) flows between a wallet and an in-process mint
//!
//! Minting onto a v3 keyset locks the quote with a NUT-20 key
//! and signs the mint transcript; swaps, sends, receives and melts sign
//! every v3 input over its input digest.

use std::collections::HashMap;

use cdk::nuts::nut00::ProofsMethods;
use cdk::nuts::{CheckStateRequest, KeySetVersion, State, Witness};
use cdk::wallet::{ReceiveOptions, SendOptions};
use cdk::Amount;
use cdk_fake_wallet::create_fake_invoice;
use cdk_integration_tests::init_pure_tests::*;

#[tokio::test]
async fn v3_nutroot_send_recovers_after_restart() {
    use std::sync::Arc;

    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::WalletBuilder;
    use cdk_common::wallet::OperationData;

    for replay_cached in [false, true] {
        let mint = create_and_start_v3_test_mint().await.unwrap();
        let mint_url = mint.mint_info().await.unwrap().urls.unwrap()[0]
            .parse()
            .unwrap();
        let path =
            std::env::temp_dir().join(format!("nutroot-recovery-{}.db", uuid::Uuid::new_v4()));
        let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let base_connector =
            DirectMintConnection::new(mint.clone()).with_swap_response_loss(replay_cached);
        let connector = Arc::new(if replay_cached {
            // When testing NUT-19 cache replay, disable /restore so recovery
            // MUST hit the request-keyed cache verbatim.
            base_connector.with_restore_disabled()
        } else {
            base_connector
        });
        let seed = [83; 64];
        let wallet = WalletBuilder::new()
            .mint_url(mint_url)
            .unit(CurrencyUnit::Sat)
            .seed(seed)
            .localstore(db.clone())
            .shared_client(connector.clone())
            .use_http_subscription()
            .build()
            .unwrap();
        fund_wallet(
            &wallet,
            64,
            Some(cdk::amount::SplitTarget::Values(vec![Amount::from(64)])),
        )
        .await
        .unwrap();
        let receiver = SecretKey::generate();
        let request = NutrootOption {
            k: receiver.public_key(),
            l: None,
            b: None,
        };
        assert!(wallet
            .prepare_send(
                Amount::from(16),
                SendOptions {
                    nutroot: Some(request.clone()),
                    ..Default::default()
                }
            )
            .await
            .unwrap()
            .confirm(None)
            .await
            .is_err());

        let sagas = wallet.localstore.get_incomplete_sagas().await.unwrap();
        let data = sagas
            .iter()
            .find_map(|s| match &s.data {
                OperationData::Swap(data) => Some(data),
                _ => None,
            })
            .unwrap();
        let outputs = data.pending_outputs.as_ref().unwrap();
        assert!(outputs.iter().any(|o| o.spend_info.is_some()));
        assert!(outputs.iter().any(|o| o.spend_info.is_none()));
        assert!(!data.input_ys.is_empty());
        let mint_url = wallet.mint_url.clone();
        drop(wallet);
        drop(db);

        let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let wallet = WalletBuilder::new()
            .mint_url(mint_url.clone())
            .unit(CurrencyUnit::Sat)
            .seed(seed)
            .localstore(db.clone())
            .shared_client(connector)
            .use_http_subscription()
            .build()
            .unwrap();
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.failed, 0);
        assert!(report.recovered >= 1);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(48));

        // The recovered Nutroot send is surfaced through the public pending-send
        // workflow so the caller can deliver the token and track its status.
        let pending_sends = wallet.get_pending_sends().await.unwrap();
        assert_eq!(pending_sends.len(), 1);
        let send_op_id = pending_sends[0];
        assert!(!wallet.check_send_status(send_op_id).await.unwrap());
        let token = wallet
            .get_pending_send_token(send_op_id)
            .await
            .unwrap()
            .expect("pending send token")
            .to_string();
        let send_saga = wallet
            .localstore
            .get_saga(&send_op_id)
            .await
            .unwrap()
            .expect("recovered pending send saga");
        match send_saga.data {
            OperationData::Send(data) => {
                let proofs = data.proofs.expect("pending send proofs");
                assert_eq!(proofs.total_amount().unwrap(), Amount::from(16));
                assert!(proofs.iter().all(|p| p.spend_info.is_some()));
            }
            other => panic!("expected send saga data, got {other:?}"),
        };
        let payee = create_test_wallet_for_mint(mint).await.unwrap();
        assert_eq!(
            payee
                .receive(
                    &token,
                    ReceiveOptions {
                        signing_keys: vec![receiver],
                        payment_request_lock: Some(request.into()),
                        ..Default::default()
                    }
                )
                .await
                .unwrap(),
            Amount::from(16)
        );
        assert!(wallet.check_send_status(send_op_id).await.unwrap());
        assert!(wallet.get_pending_sends().await.unwrap().is_empty());
        assert!(wallet.recover_incomplete_sagas().await.unwrap().is_empty());
        drop(wallet);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}

/// A v3 receive whose swap response was lost recovers after a restart from
/// the input witnesses persisted in the SQLite store.
#[tokio::test]
async fn v3_nutroot_receive_recovers_after_restart() {
    use std::sync::Arc;

    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::WalletBuilder;

    for replay_cached in [false, true] {
        let mint = create_and_start_v3_test_mint().await.unwrap();
        let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
            .parse()
            .unwrap();
        let sender = create_test_wallet_for_mint(mint.clone()).await.unwrap();
        fund_wallet(
            &sender,
            64,
            Some(cdk::amount::SplitTarget::Values(vec![Amount::from(64)])),
        )
        .await
        .unwrap();
        let receiver_key = SecretKey::generate();
        let request = NutrootOption {
            k: receiver_key.public_key(),
            l: None,
            b: None,
        };
        let token = sender
            .prepare_send(
                Amount::from(16),
                SendOptions {
                    nutroot: Some(request.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .confirm(None)
            .await
            .unwrap()
            .to_string();
        let options = ReceiveOptions {
            signing_keys: vec![receiver_key],
            payment_request_lock: Some(request.into()),
            ..Default::default()
        };

        let path = std::env::temp_dir().join(format!(
            "nutroot-receive-recovery-{}.db",
            uuid::Uuid::new_v4()
        ));
        let base_connector =
            DirectMintConnection::new(mint.clone()).with_swap_response_loss(replay_cached);
        let connector = Arc::new(if replay_cached {
            base_connector.with_restore_disabled()
        } else {
            base_connector
        });
        let seed = [84; 64];
        let build_wallet = |db: Arc<cdk_sqlite::WalletSqliteDatabase>| {
            WalletBuilder::new()
                .mint_url(mint_url.clone())
                .unit(CurrencyUnit::Sat)
                .seed(seed)
                .localstore(db)
                .shared_client(connector.clone())
                .use_http_subscription()
                .build()
                .unwrap()
        };

        let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let wallet = build_wallet(db.clone());
        assert!(wallet.receive(&token, options).await.is_err());

        // The pending inputs carry their v3 witnesses.
        let pending = wallet
            .localstore
            .get_proofs(None, None, Some(vec![State::Pending]), None)
            .await
            .unwrap();
        assert!(!pending.is_empty());
        assert!(pending.iter().all(|info| info
            .proof
            .witness
            .as_ref()
            .is_some_and(|witness| witness.as_nutroot().is_some())));
        drop(wallet);
        drop(db);

        let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let wallet = build_wallet(db.clone());
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.failed, 0);
        assert_eq!(report.recovered, 1);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(16));
        assert!(wallet.recover_incomplete_sagas().await.unwrap().is_empty());
        drop(wallet);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}

#[tokio::test]
async fn v3_nostr_wait_receives_requested_payments() {
    use std::sync::Arc;
    use std::time::Duration;

    use bitcoin::hashes::Hash as _;
    use cdk::nuts::nut10::nutroot::{Leaf, NUMS_H};
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::payment_request::CreateRequestParams;
    use cdk::wallet::wallet_repository::{WalletConfig, WalletRepositoryBuilder};
    use futures::{SinkExt, StreamExt};
    use nostr::prelude::{FinalizeEvent, Keys, PrivateDirectMessageBuilder};
    use tokio_tungstenite::tungstenite::Message;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let payer = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&payer, 128, None).await.unwrap();
    for (seed, nums, wrong_tree) in [(41, false, false), (42, true, false), (43, true, true)] {
        let receiver = SecretKey::generate();
        let preimage = [9; 32];
        let leaf = Leaf::Hashlock {
            n: 1,
            keys: vec![receiver.public_key()],
            hash: bitcoin::hashes::sha256::Hash::hash(&preimage).to_byte_array(),
        }
        .to_leaf_bytes()
        .unwrap();
        let request = NutrootOption {
            k: if nums {
                cashu::PublicKey::from_hex(NUMS_H).unwrap()
            } else {
                receiver.public_key()
            },
            l: Some(vec![leaf]),
            b: Some(vec![receiver.public_key()]),
        };
        let mut paid_request = request.clone();
        if wrong_tree {
            paid_request
                .l
                .as_mut()
                .unwrap()
                .push(Leaf::Commit { hash: [7; 32] }.to_leaf_bytes().unwrap());
        }
        let db = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let repository = WalletRepositoryBuilder::new()
            .seed([seed; 64])
            .localstore(db)
            .with_rate_limiting_disabled()
            .build()
            .await
            .unwrap();
        repository
            .get_or_create_wallet(
                payer.mint_url.clone(),
                CurrencyUnit::Sat,
                Some(
                    WalletConfig::new()
                        .with_mint_connector(Arc::new(DirectMintConnection::new(mint.clone()))),
                ),
            )
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_url = format!("ws://{}", listener.local_addr().unwrap());
        let (_, info) = repository
            .create_request(CreateRequestParams {
                transport: "nostr".to_owned(),
                nostr_relays: Some(vec![relay_url]),
                nutroot: Some(request.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let info = info.unwrap().with_receive_options(ReceiveOptions {
            signing_keys: vec![receiver],
            preimages: vec![cdk::util::hex::encode(preimage)],
            payment_request_lock: Some(paid_request.clone().into()),
            ..Default::default()
        });
        assert_eq!(info.nutroot_option(), Some(&request));
        let token = payer
            .prepare_send(
                Amount::from(16),
                SendOptions {
                    nutroot: Some(paid_request),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .confirm(None)
            .await
            .unwrap();
        let keysets: Vec<cdk::nuts::KeySetInfo> = payer
            .keysets(Default::default())
            .await
            .unwrap()
            .iter()
            .map(|ks| cdk::nuts::KeySetInfo {
                hybrid: None,
                id: ks.id,
                unit: ks.unit.clone(),
                active: ks.active.unwrap_or(true),
                input_fee_ppk: ks.input_fee_ppk,
                final_expiry: ks.final_expiry,
            })
            .collect();
        let payload = cdk_common::PaymentRequestPayload {
            id: None,
            memo: None,
            mint: payer.mint_url.clone(),
            unit: CurrencyUnit::Sat,
            proofs: token.proofs(&keysets).unwrap(),
        };
        let event =
            PrivateDirectMessageBuilder::new(info.pubkey, serde_json::to_string(&payload).unwrap())
                .finalize(&Keys::generate())
                .unwrap();
        let relay = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            while let Some(Ok(message)) = ws.next().await {
                if let Message::Text(text) = message {
                    let message: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if message[0] == "REQ" {
                        ws.send(Message::text(
                            serde_json::json!(["EVENT", message[1], event]).to_string(),
                        ))
                        .await
                        .unwrap();
                        ws.send(Message::text(
                            serde_json::json!(["EOSE", message[1]]).to_string(),
                        ))
                        .await
                        .unwrap();
                    }
                }
            }
        });
        let received = tokio::time::timeout(
            Duration::from_secs(20),
            repository.wait_for_nostr_payment(info),
        )
        .await
        .unwrap();
        if wrong_tree {
            assert!(received.is_err());
        } else {
            assert_eq!(received.unwrap(), Amount::from(16));
        }
        relay.abort();
        let _ = relay.await;
    }
}

#[tokio::test]
async fn v3_mint_send_receive_and_melt() {
    setup_tracing();
    let mint = create_and_start_v3_test_mint().await.expect("v3 mint");
    let info = mint.mint_info().await.unwrap();
    assert!(info.pubkey.is_some());
    assert!(info.nuts.nut10.supports_leaf("0001"));

    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();

    // Mint onto the v3 keyset: a locked quote signs the mint transcript.
    let funded = fund_wallet(&alice, 64, None).await.expect("fund");
    assert_eq!(funded, Amount::from(64));
    let proofs = alice.get_unspent_proofs().await.unwrap();
    assert!(proofs
        .iter()
        .all(|p| p.keyset_id.get_version().uses_nutroot()));
    assert!(proofs.iter().all(|p| p.secret.v3_point().is_ok()));

    // Send 40: the swap signs its v3 inputs; the token carries bearer keys.
    let token = alice
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("prepare send")
        .confirm(None)
        .await
        .expect("send");
    let token_str = token.to_string();
    let keysets: Vec<cdk::nuts::KeySetInfo> = alice
        .keysets(Default::default())
        .await
        .unwrap()
        .iter()
        .map(|ks| cdk::nuts::KeySetInfo {
            hybrid: None,
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
        })
        .collect();
    let sent = token.proofs(&keysets).unwrap();
    assert!(sent.iter().all(|p| p.spend_info.is_some()));
    assert!(sent.iter().all(|p| p.witness.is_none()));
    assert_eq!(alice.total_balance().await.unwrap(), Amount::from(24));

    // Carol receives: check 1 rebuilds each secret from the bearer key, and
    // the sweep signs with it.
    let received = carol
        .receive(&token_str, ReceiveOptions::default())
        .await
        .expect("receive");
    assert_eq!(received, Amount::from(40));

    // The swept proofs are spent, with their witnesses and input digests.
    let states = mint
        .check_state(&CheckStateRequest {
            ys: sent.ys().unwrap(),
        })
        .await
        .unwrap()
        .states;
    for state in &states {
        assert_eq!(state.state, State::Spent);
        assert!(matches!(state.witness, Some(Witness::Nutroot(_))));
        assert!(state.input_digest.is_some());
    }

    // Receiving the same token again fails.
    assert!(carol
        .receive(&token_str, ReceiveOptions::default())
        .await
        .is_err());

    // Carol melts: the melt transcript binds the quote amount plus reserve.
    let invoice = create_fake_invoice(10_000, String::new());
    let quote = carol
        .melt_quote(
            cdk::nuts::PaymentMethod::BOLT11,
            invoice.to_string(),
            None,
            None,
        )
        .await
        .expect("melt quote");
    let melted = carol
        .prepare_melt(&quote.id, HashMap::new())
        .await
        .expect("prepare melt")
        .confirm()
        .await
        .expect("melt");
    assert_eq!(melted.amount(), Amount::from(10));
    let left = carol.total_balance().await.unwrap();
    assert!(left < Amount::from(30), "balance {left}");
}

#[tokio::test]
async fn v3_restore_recovers_point_secrets() {
    setup_tracing();
    let mint = create_and_start_v3_test_mint().await.expect("v3 mint");
    let seed = bip39::Mnemonic::generate(12)
        .unwrap()
        .to_seed_normalized("");
    let wallet = create_test_wallet_for_mint_with_seed(mint.clone(), seed)
        .await
        .unwrap();
    fund_wallet(&wallet, 32, None).await.expect("fund");

    let restored = create_test_wallet_for_mint_with_seed(mint.clone(), seed)
        .await
        .unwrap();
    restored.restore().await.expect("restore");
    assert_eq!(restored.total_balance().await.unwrap(), Amount::from(32));

    // The restored proofs spend: their keys re-derive from the seed.
    let token = restored
        .prepare_send(Amount::from(5), SendOptions::default())
        .await
        .expect("prepare send")
        .confirm(None)
        .await
        .expect("send");
    assert!(token.value().unwrap() >= Amount::from(5));
}

#[tokio::test]
async fn v3_nutroot_payment_request_flow() {
    use cdk::nuts::nut10::nutroot::Leaf;
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::SecretKey;

    setup_tracing();
    let mint = create_and_start_v3_test_mint().await.expect("v3 mint");
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 64, None).await.expect("fund");

    // Carol requests receiver-keyed outputs with a refund leaf for a
    // co-signer, whose key is tagged blind-me.
    let carol_key = SecretKey::generate();
    let cosigner = SecretKey::generate().public_key();
    let refund = Leaf::After {
        n: 1,
        keys: vec![cosigner],
        time: cdk::util::unix_time() + 30 * 24 * 3600,
    }
    .to_leaf_bytes()
    .unwrap();
    let request = NutrootOption {
        k: carol_key.public_key(),
        l: Some(vec![refund]),
        b: Some(vec![cosigner]),
    };

    // Alice pays: the send swaps into secrets built from the request.
    let token = alice
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(request.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("prepare nutroot send")
        .confirm(None)
        .await
        .expect("nutroot send");
    let token_str = token.to_string();

    // A receiver without Carol's key, or with another request, refuses it.
    let wrong_request = NutrootOption {
        b: None,
        ..request.clone()
    };
    assert!(carol
        .receive(
            &token_str,
            ReceiveOptions {
                signing_keys: vec![carol_key.clone()],
                payment_request_lock: Some(wrong_request.into()),
                ..Default::default()
            },
        )
        .await
        .is_err());
    assert!(carol
        .receive(&token_str, ReceiveOptions::default())
        .await
        .is_err());
    // A request carrying only the legacy option cannot be paid from a v3
    // keyset.
    let legacy_only = cdk::nuts::nut18::Nut10SecretRequest::new(
        cdk::nuts::nut10::Kind::P2PK,
        carol_key.public_key().to_hex(),
        None::<Vec<Vec<String>>>,
    );
    let result = carol
        .receive(
            &token_str,
            ReceiveOptions {
                signing_keys: vec![carol_key.clone()],
                payment_request_lock: Some(legacy_only.into()),
                ..Default::default()
            },
        )
        .await;
    assert!(
        matches!(result, Err(cdk::Error::PaymentRequestLockMismatch)),
        "{result:?}"
    );

    // Carol accepts it against her request and sweeps it with the key
    // derived from E (slot 0) and the tweak.
    let received = carol
        .receive(
            &token_str,
            ReceiveOptions {
                signing_keys: vec![carol_key],
                payment_request_lock: Some(request.into()),
                ..Default::default()
            },
        )
        .await
        .expect("receive nutroot payment");
    assert_eq!(received, Amount::from(16));
}

#[tokio::test]
async fn v3_key_path_sweep_with_competing_threshold_leaf() {
    use cdk::nuts::nut10::nutroot::Leaf;
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::SecretKey;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let sender = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let payee = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let leaf_holder = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&sender, 64, None).await.unwrap();

    let payee_key = SecretKey::generate();
    let leaf_key = SecretKey::generate();
    let threshold = Leaf::Threshold {
        n: 1,
        keys: vec![leaf_key.public_key()],
    };
    let token = sender
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(NutrootOption {
                    k: payee_key.public_key(),
                    l: Some(vec![threshold.to_leaf_bytes().unwrap()]),
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .confirm(None)
        .await
        .unwrap()
        .to_string();

    let received = payee
        .receive(
            &token,
            ReceiveOptions {
                signing_keys: vec![payee_key],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(received, Amount::from(16));
    assert_eq!(payee.total_balance().await.unwrap(), received);

    let err = leaf_holder
        .receive(
            &token,
            ReceiveOptions {
                signing_keys: vec![leaf_key],
                v3_script_path: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, cdk::Error::TokenAlreadySpent), "{err}");
    assert_eq!(leaf_holder.total_balance().await.unwrap(), Amount::from(0));
    mint.stop().await.unwrap();
}

/// A token locked to a payee with a refund leaf: once the refund has opened,
/// the refund key's holder claims the token through that leaf, without the
/// payee's key and without a payment request.
#[tokio::test]
async fn v3_leaf_party_claims_a_token_by_script_path() {
    use cdk::nuts::nut10::nutroot::Leaf;
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::SecretKey;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let bob = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 64, None).await.unwrap();

    let payee = SecretKey::generate().public_key();
    let refund_key = SecretKey::generate();
    let refund = Leaf::After {
        n: 1,
        keys: vec![refund_key.public_key()],
        time: cdk::util::unix_time() - 3600,
    }
    .to_leaf_bytes()
    .unwrap();
    let token = alice
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(NutrootOption {
                    k: payee,
                    l: Some(vec![refund]),
                    b: Some(vec![refund_key.public_key()]),
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .confirm(None)
        .await
        .unwrap()
        .to_string();

    // Refused unless the caller accepts a script-path receive.
    let mut options = ReceiveOptions {
        signing_keys: vec![refund_key],
        ..Default::default()
    };
    assert!(bob.receive(&token, options.clone()).await.is_err());
    options.v3_script_path = true;
    assert_eq!(
        bob.receive(&token, options).await.unwrap(),
        Amount::from(16)
    );
    assert_eq!(bob.total_balance().await.unwrap(), Amount::from(16));
    mint.stop().await.unwrap();
}

/// A NUMS lock can only be swept by revealing a leaf. Exercise both plain
/// and NUT-28 blinded leaf keys, and refuse a hashlock without its preimage.
#[tokio::test]
async fn v3_nums_payment_sweeps_threshold_and_hashlock_leaves() {
    use bitcoin::hashes::{sha256, Hash};
    use cdk::nuts::nut10::nutroot::{Leaf, NUMS_H};
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::SecretKey;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 64, None).await.unwrap();

    let receiver = SecretKey::generate();
    let preimage = [42u8; 32];
    for blinded in [false, true] {
        let leaf = match blinded {
            false => Leaf::Threshold {
                n: 1,
                keys: vec![receiver.public_key()],
            },
            true => Leaf::Hashlock {
                n: 1,
                keys: vec![receiver.public_key()],
                hash: sha256::Hash::hash(&preimage).to_byte_array(),
            },
        };
        let request = NutrootOption {
            k: cashu::PublicKey::from_hex(NUMS_H).unwrap(),
            l: Some(vec![leaf.to_leaf_bytes().unwrap()]),
            b: blinded.then(|| vec![receiver.public_key()]),
        };
        let token = alice
            .prepare_send(
                Amount::from(16),
                SendOptions {
                    nutroot: Some(request.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .confirm(None)
            .await
            .unwrap();
        let mut options = ReceiveOptions {
            signing_keys: vec![receiver.clone()],
            payment_request_lock: Some(request.into()),
            ..Default::default()
        };
        if blinded {
            assert!(carol
                .receive(&token.to_string(), options.clone())
                .await
                .is_err());
            options.preimages = vec![cashu::util::hex::encode(preimage)];
        }
        assert_eq!(
            carol.receive(&token.to_string(), options).await.unwrap(),
            Amount::from(16)
        );
    }
    assert_eq!(carol.total_balance().await.unwrap(), Amount::from(32));
    mint.stop().await.unwrap();
}

#[tokio::test]
async fn v3_nutroot_rejects_legacy_keysets() {
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::SecretKey;

    let mint = create_and_start_test_mint().await.unwrap();
    let wallet = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&wallet, 32, None).await.unwrap();
    let error = wallet
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(NutrootOption {
                    k: SecretKey::generate().public_key(),
                    l: None,
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .expect_err("legacy keysets are rejected before reservation");
    assert!(matches!(error, cdk::Error::NutrootRequiresV3Keyset));
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(32));
    assert!(wallet.get_reserved_proofs().await.unwrap().is_empty());
    mint.stop().await.unwrap();
}

/// NUT-18: each proof follows the option for its keyset. The public
/// payment-request entry point, with every combination of `nut10` and
/// `nutroot` on both keyset families. A refused request reserves nothing.
#[tokio::test]
async fn pay_request_enforces_the_locking_policy_per_keyset_family() {
    use cdk::nuts::nut18::{Nut10SecretRequest, NutrootOption, PaymentRequest};
    use cdk::nuts::{CurrencyUnit, Kind, SecretKey, Transport, TransportType};

    setup_tracing();
    let nut10 = Nut10SecretRequest::new(
        Kind::P2PK,
        SecretKey::generate().public_key().to_hex(),
        None::<Vec<Vec<String>>>,
    );
    let nutroot = NutrootOption {
        k: SecretKey::generate().public_key(),
        l: None,
        b: None,
    };
    let request = |nut10: Option<Nut10SecretRequest>, nutroot: Option<NutrootOption>| {
        PaymentRequest {
            payment_id: None,
            amount: Some(Amount::from(8)),
            unit: Some(CurrencyUnit::Sat),
            single_use: None,
            mints: vec![],
            mint_preferred: None,
            supported_methods: vec![],
            description: None,
            // Nostr delivery is not consulted at prepare time.
            transports: vec![Transport {
                _type: TransportType::Nostr,
                target: "nprofile1qy28wumn8ghj7un9d3shjtnyv9kh2uewd9hsz9mhwden5te0wfjkccte9curxven9eehqctrv5hszrthwden5te0dehhxtnvdakqqgydaqy7curk439ykptkysv7udhdhu68sucm295akqefdehkf0d495cwunl5".to_string(),
                tags: vec![vec!["n".to_string(), "17".to_string()]],
            }],
            nut10,
            nutroot,
        }
    };

    for v3 in [false, true] {
        let mint = match v3 {
            true => create_and_start_v3_test_mint().await.unwrap(),
            false => create_and_start_test_mint().await.unwrap(),
        };
        let wallet = std::sync::Arc::new(create_test_wallet_for_mint(mint.clone()).await.unwrap());
        fund_wallet(&wallet, 32, None).await.unwrap();

        // (nut10, nutroot, payable from this keyset family)
        let cases = [
            (None, None, true),
            (Some(nut10.clone()), None, !v3),
            (None, Some(nutroot.clone()), v3),
            (Some(nut10.clone()), Some(nutroot.clone()), true),
        ];
        for (nut10, nutroot, payable) in cases {
            let label = format!(
                "v3={v3} nut10={} nutroot={}",
                nut10.is_some(),
                nutroot.is_some()
            );
            let result = wallet
                .prepare_pay_request(request(nut10, nutroot.clone()), None)
                .await;
            match (payable, result) {
                (true, Ok(prepared)) => prepared.cancel().await.expect("cancel"),
                (false, Err(error)) => {
                    if !v3 {
                        assert!(
                            matches!(error, cdk::Error::NutrootRequiresV3Keyset),
                            "{label}: {error}"
                        );
                    }
                }
                (true, Err(error)) => panic!("{label}: refused: {error}"),
                (false, Ok(_)) => panic!("{label}: must be refused"),
            }
            assert!(
                wallet.get_reserved_proofs().await.unwrap().is_empty(),
                "{label}"
            );
            assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(32));
        }
        mint.stop().await.unwrap();
    }
}

/// v3 token proofs carry spend info rather than a witness; melting a token
/// directly signs the melt transcript from it. A token whose keys the wallet
/// cannot recover is refused before the quote or proofs change state.
#[tokio::test]
async fn v3_melt_token_signs_from_spend_info() {
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::SecretKey;
    use cdk::wallet::MeltPrepareOptions;

    setup_tracing();
    let mint = create_and_start_v3_test_mint().await.expect("v3 mint");
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 128, None).await.expect("fund");

    let melt_quote = || async {
        let invoice = create_fake_invoice(10_000, String::new());
        carol
            .melt_quote(
                cdk::nuts::PaymentMethod::BOLT11,
                invoice.to_string(),
                None,
                None,
            )
            .await
            .expect("melt quote")
    };

    // A bearer token melts as is.
    let bearer = alice
        .prepare_send(Amount::from(40), SendOptions::default())
        .await
        .expect("prepare send")
        .confirm(None)
        .await
        .expect("send");
    let quote = melt_quote().await;
    let melted = carol
        .prepare_melt_token(&quote.id, &bearer.to_string(), HashMap::new())
        .await
        .expect("prepare melt token")
        .confirm()
        .await
        .expect("melt token");
    assert_eq!(melted.amount(), Amount::from(10));

    // A receiver-keyed token needs the receiver key.
    let carol_key = SecretKey::generate();
    let keyed = alice
        .prepare_send(
            Amount::from(40),
            SendOptions {
                nutroot: Some(NutrootOption {
                    k: carol_key.public_key(),
                    l: None,
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .expect("prepare nutroot send")
        .confirm(None)
        .await
        .expect("nutroot send")
        .to_string();
    let quote = melt_quote().await;
    let error = carol
        .prepare_melt_token(&quote.id, &keyed, HashMap::new())
        .await
        .expect_err("no key for the token");
    assert!(
        matches!(error, cdk::Error::V3ProofNotSpendable),
        "unexpected error: {error}"
    );
    assert!(carol.get_reserved_proofs().await.unwrap().is_empty());

    // The quote was not reserved: the same quote melts with the key.
    let melted = carol
        .prepare_melt_token_with_options(
            &quote.id,
            &keyed,
            MeltPrepareOptions {
                signing_keys: vec![carol_key],
                ..Default::default()
            },
        )
        .await
        .expect("prepare melt token with key")
        .confirm()
        .await
        .expect("melt keyed token");
    assert_eq!(melted.amount(), Amount::from(10));
    mint.stop().await.unwrap();
}

/// Cancelling a melt of receiver-keyed (`E`) v3 proofs must never persist the
/// `E`-derived spending key onto the stored proof. Offline send must refuse the
/// non-bearer proof, and online send must swap it into a fresh bearer proof
/// using the caller's signing key.
#[tokio::test]
async fn v3_cancelled_melt_preserves_receiver_spend_info_and_never_leaks_key() {
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::{MeltPrepareOptions, SendKind};

    setup_tracing();
    let mint = create_and_start_v3_test_mint().await.expect("v3 mint");
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let dave = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 128, None).await.expect("fund");

    let carol_key = SecretKey::generate();
    let keyed_token = alice
        .prepare_send(
            Amount::from(40),
            SendOptions {
                nutroot: Some(NutrootOption {
                    k: carol_key.public_key(),
                    l: None,
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .expect("prepare nutroot send")
        .confirm(None)
        .await
        .expect("nutroot send");

    let invoice = create_fake_invoice(10_000, String::new());
    let quote = carol
        .melt_quote(
            cdk::nuts::PaymentMethod::BOLT11,
            invoice.to_string(),
            None,
            None,
        )
        .await
        .expect("melt quote");

    let prepared_melt = carol
        .prepare_melt_token_with_options(
            &quote.id,
            &keyed_token.to_string(),
            MeltPrepareOptions {
                signing_keys: vec![carol_key.clone()],
                ..Default::default()
            },
        )
        .await
        .expect("prepare melt token with key");
    prepared_melt.cancel().await.expect("cancel prepared melt");

    // Stored unspent proofs must still carry ephemeral key `E` and never bearer `k`.
    let unspent = carol.get_unspent_proofs().await.expect("unspent proofs");
    assert!(!unspent.is_empty());
    assert_eq!(unspent.total_amount().unwrap(), Amount::from(40));
    let mut derived_keys = Vec::new();
    for proof in &unspent {
        let si = proof
            .spend_info
            .as_ref()
            .expect("receiver-keyed spend_info must remain intact");
        assert!(
            si.k.is_none(),
            "E-derived key must never be persisted as bearer k"
        );
        assert!(si.e.is_some(), "ephemeral key E must remain intact");
        let reconstructed = si
            .reconstruct(
                &proof.secret.v3_point().expect("v3 secret point"),
                Some(&carol_key),
            )
            .expect("reconstruct receiver-keyed proof");
        derived_keys.push(reconstructed.key_path_key.expect("E-derived key path"));
    }

    // Offline send must refuse non-bearer v3 proofs rather than emitting them unswapped.
    assert!(
        carol
            .prepare_send(
                Amount::from(40),
                SendOptions {
                    send_kind: SendKind::OfflineExact,
                    signing_keys: vec![carol_key.clone()],
                    ..Default::default()
                },
            )
            .await
            .is_err(),
        "offline send must refuse non-bearer v3 proofs"
    );

    // Online send with the receiver's signing key swaps into a fresh bearer proof
    // whose bearer key is independent of every E-derived key.
    let sent = carol
        .prepare_send(
            Amount::from(32),
            SendOptions {
                signing_keys: vec![carol_key],
                ..Default::default()
            },
        )
        .await
        .expect("prepare online send of non-bearer v3 proofs")
        .confirm(None)
        .await
        .expect("confirm online send");
    let keysets: Vec<cdk::nuts::KeySetInfo> = carol
        .keysets(Default::default())
        .await
        .unwrap()
        .iter()
        .map(|ks| cdk::nuts::KeySetInfo {
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
            hybrid: None,
        })
        .collect();
    let sent_proofs = sent.proofs(&keysets).expect("decode sent token proofs");
    assert!(!sent_proofs.is_empty());
    for proof in &sent_proofs {
        let si = proof.spend_info.as_ref().expect("fresh bearer spend_info");
        assert!(si.e.is_none());
        let bearer_k = si.k.as_ref().expect("fresh bearer key k");
        assert!(
            !derived_keys.contains(bearer_k),
            "sent token must never leak an E-derived key"
        );
    }
    assert_eq!(
        dave.receive(&sent.to_string(), ReceiveOptions::default())
            .await
            .expect("dave receives fresh bearer token"),
        Amount::from(32)
    );
    assert_eq!(carol.total_balance().await.unwrap(), Amount::from(8));
    assert_eq!(dave.unit, CurrencyUnit::Sat);
    mint.stop().await.unwrap();
}

/// Wallet-generated keys persisted via `generate_public_key` are used
/// automatically for receiving and melting Nutroot payments without passing
/// `signing_keys` explicitly.
#[tokio::test]
async fn v3_wallet_stored_key_receives_and_melts_without_explicit_signing_keys() {
    use cdk::nuts::nut18::NutrootOption;

    setup_tracing();
    let mint = create_and_start_v3_test_mint().await.expect("v3 mint");
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 128, None).await.expect("fund");

    let stored_key = carol
        .generate_public_key()
        .await
        .expect("generate wallet key");
    let request = NutrootOption {
        k: stored_key,
        l: None,
        b: None,
    };

    // 1. Receive locked payment without explicit signing_keys.
    let receive_token = alice
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(request.clone()),
                ..Default::default()
            },
        )
        .await
        .expect("prepare send for receive")
        .confirm(None)
        .await
        .expect("confirm send for receive")
        .to_string();
    assert_eq!(
        carol
            .receive(
                &receive_token,
                ReceiveOptions {
                    payment_request_lock: Some(request.clone().into()),
                    ..Default::default()
                },
            )
            .await
            .expect("receive with wallet-stored key"),
        Amount::from(16)
    );

    // 2. Melt locked token directly without explicit signing_keys.
    let melt_token = alice
        .prepare_send(
            Amount::from(40),
            SendOptions {
                nutroot: Some(request),
                ..Default::default()
            },
        )
        .await
        .expect("prepare send for melt")
        .confirm(None)
        .await
        .expect("confirm send for melt")
        .to_string();
    let invoice = create_fake_invoice(10_000, String::new());
    let quote = carol
        .melt_quote(
            cdk::nuts::PaymentMethod::BOLT11,
            invoice.to_string(),
            None,
            None,
        )
        .await
        .expect("melt quote");
    let melted = carol
        .prepare_melt_token(&quote.id, &melt_token, HashMap::new())
        .await
        .expect("prepare melt token with wallet-stored key")
        .confirm()
        .await
        .expect("confirm melt token");
    assert_eq!(melted.amount(), Amount::from(10));
    mint.stop().await.unwrap();
}

/// A multi-input v3 receive persists `input_ys` and recovers after a restart
/// even when the SQLite store returns pending rows in a different order than
/// the original swap request's inputs.
#[tokio::test]
async fn v3_nutroot_multi_input_receive_recovers_after_restart() {
    use std::sync::Arc;

    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::WalletBuilder;
    use cdk_common::wallet::OperationData;

    for replay_cached in [false, true] {
        let mint = create_and_start_v3_test_mint().await.unwrap();
        let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
            .parse()
            .unwrap();
        let sender = create_test_wallet_for_mint(mint.clone()).await.unwrap();
        fund_wallet(&sender, 64, None).await.unwrap();
        let receiver_key = SecretKey::generate();
        let request = NutrootOption {
            k: receiver_key.public_key(),
            l: None,
            b: None,
        };
        // 31 = 16 + 8 + 4 + 2 + 1 guarantees multiple v3 inputs.
        let token = sender
            .prepare_send(
                Amount::from(31),
                SendOptions {
                    nutroot: Some(request.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .confirm(None)
            .await
            .unwrap()
            .to_string();
        let options = ReceiveOptions {
            signing_keys: vec![receiver_key],
            payment_request_lock: Some(request.into()),
            ..Default::default()
        };

        let path = std::env::temp_dir().join(format!(
            "nutroot-multi-receive-recovery-{}.db",
            uuid::Uuid::new_v4()
        ));
        let base_connector =
            DirectMintConnection::new(mint.clone()).with_swap_response_loss(replay_cached);
        let connector = Arc::new(if replay_cached {
            base_connector.with_restore_disabled()
        } else {
            base_connector
        });
        let seed = [85; 64];
        let build_wallet = |db: Arc<cdk_sqlite::WalletSqliteDatabase>| {
            WalletBuilder::new()
                .mint_url(mint_url.clone())
                .unit(CurrencyUnit::Sat)
                .seed(seed)
                .localstore(db)
                .shared_client(connector.clone())
                .use_http_subscription()
                .build()
                .unwrap()
        };

        let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let wallet = build_wallet(db.clone());
        assert!(wallet.receive(&token, options).await.is_err());

        let sagas = wallet.localstore.get_incomplete_sagas().await.unwrap();
        let data = sagas
            .iter()
            .find_map(|s| match &s.data {
                OperationData::Receive(data) => Some(data),
                _ => None,
            })
            .expect("incomplete receive saga");
        assert!(
            data.input_ys.len() >= 5,
            "expected multi-input receive input_ys, got {}",
            data.input_ys.len()
        );
        drop(wallet);
        drop(db);

        let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
        let wallet = build_wallet(db.clone());
        let report = wallet.recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.failed, 0);
        assert_eq!(report.recovered, 1);
        assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(31));
        assert!(wallet.recover_incomplete_sagas().await.unwrap().is_empty());
        drop(wallet);
        drop(db);
        std::fs::remove_file(path).unwrap();
        mint.stop().await.unwrap();
    }
}

/// V3 mint recovery replays the exact persisted signature so it hits a
/// request-keyed NUT-19 cache even when `/restore` is unavailable and the
/// quote's `amount_issued` has already advanced at the mint.
#[tokio::test]
async fn v3_mint_recovery_hits_request_keyed_cache_without_restore() {
    use std::sync::Arc;

    use cdk::nuts::{CurrencyUnit, PaymentMethod};
    use cdk::wallet::WalletBuilder;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
        .parse()
        .unwrap();
    let path = std::env::temp_dir().join(format!(
        "nutroot-mint-replay-recovery-{}.db",
        uuid::Uuid::new_v4()
    ));
    let connector = Arc::new(
        DirectMintConnection::new(mint.clone())
            .with_mint_response_loss(true)
            .with_restore_disabled(),
    );
    let seed = [86; 64];
    let build_wallet = |db: Arc<cdk_sqlite::WalletSqliteDatabase>| {
        WalletBuilder::new()
            .mint_url(mint_url.clone())
            .unit(CurrencyUnit::Sat)
            .seed(seed)
            .localstore(db)
            .shared_client(connector.clone())
            .use_http_subscription()
            .build()
            .unwrap()
    };

    let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
    let wallet = build_wallet(db.clone());
    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(32)), None, None)
        .await
        .unwrap();
    for _ in 0..50 {
        let status = wallet.check_mint_quote_status(&quote.id).await.unwrap();
        if status.state == cdk::nuts::MintQuoteState::Paid {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(wallet
        .mint(&quote.id, cdk::amount::SplitTarget::None, None)
        .await
        .is_err());
    let incomplete = wallet.localstore.get_incomplete_sagas().await.unwrap();
    assert_eq!(incomplete.len(), 1);
    match &incomplete[0].data {
        cdk_common::wallet::OperationData::Mint(data) => {
            assert!(
                data.signature.is_some(),
                "v3 mint saga must persist its signature for exact NUT-19 replay"
            );
        }
        other => panic!("expected mint saga data, got {other:?}"),
    }
    drop(wallet);
    drop(db);

    let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
    let wallet = build_wallet(db.clone());
    let report = wallet.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.failed, 0);
    assert_eq!(report.recovered, 1);
    assert_eq!(wallet.total_balance().await.unwrap(), Amount::from(32));
    assert!(wallet.recover_incomplete_sagas().await.unwrap().is_empty());
    drop(wallet);
    drop(db);
    std::fs::remove_file(path).unwrap();
    mint.stop().await.unwrap();
}

/// If a send fails during `with_bearer_spend_info` (e.g. an external Check-2 v3
/// proof with neither `spend_info` nor a derivation index), the proof must
/// revert cleanly from `Reserved` back to `Unspent` instead of getting stuck.
/// Sending that same Check-2 proof WITH its matching key in `signing_keys`
/// routes through a swap and succeeds.
#[tokio::test]
async fn v3_failed_send_reverts_proof_to_unspent() {
    use cdk::nuts::CurrencyUnit;
    use cdk_common::wallet::ProofInfo;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let bob = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(
        &alice,
        16,
        Some(cdk::amount::SplitTarget::Values(vec![Amount::from(16)])),
    )
    .await
    .unwrap();

    // Extract the proof's bearer key from a normal send token, strip
    // `spend_info`, and store it in bob's DB without a derivation index
    // (simulating an external Check-2 proof left unspent).
    let token = alice
        .prepare_send(Amount::from(16), SendOptions::default())
        .await
        .unwrap()
        .confirm(None)
        .await
        .unwrap();
    let keysets: Vec<cdk::nuts::KeySetInfo> = alice
        .keysets(Default::default())
        .await
        .unwrap()
        .iter()
        .map(|ks| cdk::nuts::KeySetInfo {
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
            hybrid: None,
        })
        .collect();
    let mut external_proof = token.proofs(&keysets).unwrap().remove(0);
    let check2_key = external_proof
        .spend_info
        .take()
        .and_then(|si| si.k)
        .expect("bearer key k");
    let info = ProofInfo::new(
        external_proof,
        bob.mint_url.clone(),
        State::Unspent,
        CurrencyUnit::Sat,
    )
    .unwrap();
    let proof_y = info.y;
    bob.localstore
        .update_proofs(vec![info], vec![])
        .await
        .unwrap();
    bob.keysets(Default::default()).await.unwrap();

    // Without the key, prepare_send filters out the unspendable external Check-2
    // proof and leaves it Unspent.
    let err = bob
        .prepare_send(Amount::from(16), SendOptions::default())
        .await
        .expect_err("missing v3 bearer key must exclude external proof during prepare");
    assert!(
        matches!(err, cdk::Error::InsufficientFunds),
        "unexpected error: {err}"
    );

    let stored = bob
        .localstore
        .get_proofs_by_ys(vec![proof_y])
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].state,
        State::Unspent,
        "excluded external proof must stay Unspent"
    );

    // With the matching key in `signing_keys`, exact online send routes through
    // a swap and produces a fresh bearer token spendable by Carol.
    let sent = bob
        .prepare_send(
            Amount::from(16),
            SendOptions {
                signing_keys: vec![check2_key],
                ..Default::default()
            },
        )
        .await
        .expect("prepare send with Check-2 key")
        .confirm(None)
        .await
        .expect("confirm send with Check-2 key");
    assert_eq!(
        carol
            .receive(&sent.to_string(), ReceiveOptions::default())
            .await
            .expect("carol receives swapped bearer token"),
        Amount::from(16)
    );

    // Also verify confirm-time rollback: prepare a seed-derived proof, then
    // drop its derivation index before confirm so `with_bearer_spend_info` fails;
    // confirm must revert the proof from Reserved back to Unspent.
    fund_wallet(
        &bob,
        16,
        Some(cdk::amount::SplitTarget::Values(vec![Amount::from(16)])),
    )
    .await
    .unwrap();
    let prepared_seed = bob
        .prepare_send(Amount::from(16), SendOptions::default())
        .await
        .expect("prepare seed-derived send");
    let mut reserved = bob
        .localstore
        .get_proofs(None, None, Some(vec![State::Reserved]), None)
        .await
        .unwrap();
    assert_eq!(reserved.len(), 1);
    let seed_y = reserved[0].y;
    reserved[0].derivation_index = None;
    bob.localstore
        .update_proofs(vec![], vec![seed_y])
        .await
        .unwrap();
    bob.localstore
        .update_proofs(reserved, vec![])
        .await
        .unwrap();
    let confirm_err = prepared_seed
        .confirm(None)
        .await
        .expect_err("confirm without derivation index must fail");
    assert!(
        matches!(confirm_err, cdk::Error::V3ProofNotSpendable),
        "unexpected error: {confirm_err}"
    );
    let reverted = bob.localstore.get_proofs_by_ys(vec![seed_y]).await.unwrap();
    assert_eq!(reverted.len(), 1);
    assert_eq!(
        reverted[0].state,
        State::Unspent,
        "failed confirm must revert proof to Unspent, not leave it PendingSpent"
    );
    mint.stop().await.unwrap();
}

/// On a fee-charging v3 keyset:
/// 1. Selecting an exact-denomination receiver-keyed proof with `include_fee = false`
///    accounts for the mandatory swap's input fee by pulling in an extra proof.
/// 2. Automatic `prepare_melt` (which selects proofs into `proofs_to_swap`)
///    resolves wallet-stored keys for receiver-keyed proofs cleanly.
#[tokio::test]
async fn v3_fee_charging_send_and_auto_melt_with_wallet_stored_key() {
    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::PaymentMethod;

    setup_tracing();
    // 1000 ppk = 1 sat input fee per proof.
    let mint = create_v3_mint_with_fee(1000).await.expect("fee v3 mint");
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let dave = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    fund_wallet(&alice, 128, None).await.expect("fund alice");

    // Give carol a wallet-stored key, a receiver-keyed 16-sat proof (via
    // cancelled melt so it stays unspent with `spend_info.e`), and an extra
    // 16-sat regular proof to cover fees and automatic melt.
    let stored_key = carol
        .generate_public_key()
        .await
        .expect("generate wallet key");
    let request = NutrootOption {
        k: stored_key,
        l: None,
        b: None,
    };
    let keyed_token = alice
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(request),
                ..Default::default()
            },
        )
        .await
        .expect("prepare nutroot send")
        .confirm(None)
        .await
        .expect("confirm nutroot send")
        .to_string();
    let cancel_quote = carol
        .melt_quote(
            PaymentMethod::BOLT11,
            create_fake_invoice(10_000, String::new()).to_string(),
            None,
            None,
        )
        .await
        .expect("cancel melt quote");
    carol
        .prepare_melt_token(&cancel_quote.id, &keyed_token, HashMap::new())
        .await
        .expect("prepare melt token with stored key")
        .cancel()
        .await
        .expect("cancel melt");
    fund_wallet(
        &carol,
        8,
        Some(cdk::amount::SplitTarget::Values(vec![Amount::from(8)])),
    )
    .await
    .expect("fund carol fee cover");

    // 1. Exact-denomination 16-sat send with `include_fee = false`: the 16-sat
    //    receiver-keyed proof forces a swap (which costs input fees), so
    //    selection must pull in the 8-sat proof to cover the swap fee.
    let sent = carol
        .prepare_send(
            Amount::from(16),
            SendOptions {
                include_fee: false,
                ..Default::default()
            },
        )
        .await
        .expect("prepare send must cover mandatory swap fee")
        .confirm(None)
        .await
        .expect("confirm send");
    assert_eq!(
        dave.receive(&sent.to_string(), ReceiveOptions::default())
            .await
            .expect("dave receives"),
        Amount::from(15) // 16 - 1 sat input fee on receive
    );

    // 2. Now give carol another receiver-keyed 32-sat proof via cancelled melt
    //    and run automatic `prepare_melt` (which selects it into proofs_to_swap).
    let keyed_token_2 = alice
        .prepare_send(
            Amount::from(32),
            SendOptions {
                nutroot: Some(NutrootOption {
                    k: stored_key,
                    l: None,
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .expect("prepare nutroot send 2")
        .confirm(None)
        .await
        .expect("confirm nutroot send 2")
        .to_string();
    let cancel_quote_2 = carol
        .melt_quote(
            PaymentMethod::BOLT11,
            create_fake_invoice(10_000, String::new()).to_string(),
            None,
            None,
        )
        .await
        .expect("cancel melt quote 2");
    carol
        .prepare_melt_token(&cancel_quote_2.id, &keyed_token_2, HashMap::new())
        .await
        .expect("prepare melt token 2")
        .cancel()
        .await
        .expect("cancel melt 2");

    let auto_quote = carol
        .melt_quote(
            PaymentMethod::BOLT11,
            create_fake_invoice(10_000, String::new()).to_string(),
            None,
            None,
        )
        .await
        .expect("auto melt quote");
    let melted = carol
        .prepare_melt(&auto_quote.id, HashMap::new())
        .await
        .expect("automatic prepare_melt resolves wallet-stored key")
        .confirm()
        .await
        .expect("confirm automatic melt");
    assert_eq!(melted.amount(), Amount::from(10));
    mint.stop().await.unwrap();
}

/// Recovered fee-paying Nutroot sends preserve `include_memo: false`,
/// requested amount, total fee (`swap_fee + send_fee`), and metadata, and
/// survive an interruption after swap outputs are saved and the child swap
/// saga is deleted before the parent send writes `TokenCreated`.
#[tokio::test]
async fn v3_nutroot_send_recovery_preserves_accounting_memo_and_survives_handoff_crash() {
    use std::sync::Arc;

    use cdk::nuts::nut18::NutrootOption;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::{SendMemo, WalletBuilder};
    use cdk_common::wallet::{
        OperationData, ProofInfo, SendOperationData, SendSagaState, TransactionDirection,
        TransactionId, WalletSaga, WalletSagaState,
    };

    let mint = create_v3_mint_with_fee(1000).await.expect("fee v3 mint");
    let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
        .parse()
        .unwrap();
    let path = std::env::temp_dir().join(format!(
        "nutroot-send-accounting-recovery-{}.db",
        uuid::Uuid::new_v4()
    ));
    let connector = Arc::new(DirectMintConnection::new(mint.clone()).with_swap_response_loss(true));
    let seed = [88; 64];
    let build_wallet = |db: Arc<cdk_sqlite::WalletSqliteDatabase>| {
        WalletBuilder::new()
            .mint_url(mint_url.clone())
            .unit(CurrencyUnit::Sat)
            .seed(seed)
            .localstore(db)
            .shared_client(connector.clone())
            .use_http_subscription()
            .build()
            .unwrap()
    };

    let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
    let wallet = build_wallet(db.clone());
    fund_wallet(
        &wallet,
        64,
        Some(cdk::amount::SplitTarget::Values(vec![Amount::from(64)])),
    )
    .await
    .unwrap();

    let receiver = SecretKey::generate();
    let request = NutrootOption {
        k: receiver.public_key(),
        l: None,
        b: None,
    };
    let metadata = HashMap::from([("order".to_owned(), "42".to_owned())]);
    let prepared = wallet
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(request.clone()),
                include_fee: true,
                memo: Some(SendMemo {
                    memo: "private-memo".to_owned(),
                    include_memo: false,
                }),
                metadata: metadata.clone(),
                ..Default::default()
            },
        )
        .await
        .expect("prepare fee-paying nutroot send");
    let expected_total_fee = prepared.fee();
    assert!(expected_total_fee >= Amount::from(2));
    assert!(prepared.confirm(None).await.is_err());
    drop(wallet);
    drop(db);

    let db = Arc::new(cdk_sqlite::WalletSqliteDatabase::new(&path).await.unwrap());
    let wallet = build_wallet(db.clone());
    let report = wallet.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report.failed, 0);
    assert!(report.recovered >= 1);

    let pending = wallet.get_pending_sends().await.unwrap();
    assert_eq!(pending.len(), 1);
    let send_op_id = pending[0];
    let recovered_token = wallet
        .get_pending_send_token(send_op_id)
        .await
        .unwrap()
        .expect("recovered pending send token");
    assert_eq!(
        recovered_token.memo(),
        &None,
        "include_memo: false must not leak the memo into the recovered token"
    );

    let tx = wallet
        .localstore
        .get_transaction(TransactionId::from_saga_id(send_op_id))
        .await
        .unwrap()
        .expect("recovered outgoing transaction");
    assert_eq!(tx.direction, TransactionDirection::Outgoing);
    assert_eq!(tx.amount, Amount::from(16));
    assert_eq!(tx.fee, expected_total_fee);
    assert_eq!(tx.metadata, metadata);
    assert_eq!(tx.memo, None);

    // Part 2: simulate interruption AFTER `SwapSaga::execute` saved locked
    // outputs linked to a parent Send saga and deleted the child Swap saga,
    // before `SendSaga::confirm` wrote `TokenCreated`.
    let keysets: Vec<cdk::nuts::KeySetInfo> = wallet
        .keysets(Default::default())
        .await
        .unwrap()
        .iter()
        .map(|ks| cdk::nuts::KeySetInfo {
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
            hybrid: None,
        })
        .collect();
    let locked_proofs = recovered_token.proofs(&keysets).unwrap();
    let crash_send_id = uuid::Uuid::new_v4();
    let linked_infos: Vec<ProofInfo> = locked_proofs
        .iter()
        .cloned()
        .map(|p| {
            ProofInfo::new_with_operations(
                p,
                mint_url.clone(),
                State::Reserved,
                CurrencyUnit::Sat,
                Some(crash_send_id),
                Some(crash_send_id),
            )
        })
        .collect::<Result<_, _>>()
        .unwrap();
    wallet.localstore.delete_saga(&send_op_id).await.unwrap();
    wallet
        .localstore
        .update_proofs(linked_infos, vec![])
        .await
        .unwrap();
    wallet
        .localstore
        .add_saga(WalletSaga::new(
            crash_send_id,
            WalletSagaState::Send(SendSagaState::ProofsReserved),
            Amount::from(16),
            mint_url.clone(),
            CurrencyUnit::Sat,
            OperationData::Send(SendOperationData {
                amount: Amount::from(16),
                memo: Some("private-memo".to_owned()),
                include_memo: false,
                fee: Some(expected_total_fee),
                metadata: metadata.clone(),
                ..Default::default()
            }),
        ))
        .await
        .unwrap();

    let report2 = wallet.recover_incomplete_sagas().await.unwrap();
    assert_eq!(report2.failed, 0);
    assert_eq!(report2.compensated, 0);
    assert!(report2.recovered >= 1);
    let handoff_token = wallet
        .get_pending_send_token(crash_send_id)
        .await
        .unwrap()
        .expect("parent send promoted from linked locked outputs");
    assert_eq!(handoff_token.memo(), &None);

    let payee = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    assert_eq!(
        payee
            .receive(
                &handoff_token.to_string(),
                ReceiveOptions {
                    signing_keys: vec![receiver],
                    payment_request_lock: Some(request.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        Amount::from(16)
    );
    assert!(wallet.check_send_status(crash_send_id).await.unwrap());
    drop(wallet);
    drop(db);
    std::fs::remove_file(path).unwrap();
    mint.stop().await.unwrap();
}

/// If a transient quote-status lookup fails during v3 `mint` preparation (after
/// reserving the quote, before `post_mint` is dispatched), the reservation is
/// released immediately so a direct `wallet.mint(...)` retry succeeds without
/// requiring separate saga recovery.
#[tokio::test]
async fn v3_mint_releases_quote_reservation_on_status_read_error() {
    use std::sync::Arc;

    use cdk::nuts::{CurrencyUnit, MintQuoteState, PaymentMethod};
    use cdk::wallet::WalletBuilder;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
        .parse()
        .unwrap();
    let connector = Arc::new(DirectMintConnection::new(mint.clone()));
    let db = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
    let wallet = WalletBuilder::new()
        .mint_url(mint_url.clone())
        .unit(CurrencyUnit::Sat)
        .seed([89; 64])
        .localstore(db.clone())
        .shared_client(connector.clone())
        .use_http_subscription()
        .build()
        .unwrap();

    let quote = wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(16)), None, None)
        .await
        .unwrap();
    for _ in 0..50 {
        let status = wallet.check_mint_quote_status(&quote.id).await.unwrap();
        if status.state == MintQuoteState::Paid {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Now arm a single transient failure on `get_mint_quote_status` (triggered
    // by `refresh_reserved_mint_quote_accounting` inside v3 prepare).
    let failing_connector =
        Arc::new(DirectMintConnection::new(mint.clone()).with_mint_quote_status_fail_once());
    let wallet_retry = WalletBuilder::new()
        .mint_url(mint_url)
        .unit(CurrencyUnit::Sat)
        .seed([89; 64])
        .localstore(db)
        .shared_client(failing_connector)
        .use_http_subscription()
        .build()
        .unwrap();

    assert!(
        wallet_retry
            .mint(&quote.id, cdk::amount::SplitTarget::None, None)
            .await
            .is_err(),
        "first mint attempt should fail on transient status read error"
    );

    // Direct retry MUST succeed immediately without running `recover_incomplete_sagas`.
    let proofs = wallet_retry
        .mint(&quote.id, cdk::amount::SplitTarget::None, None)
        .await
        .expect("direct mint retry must succeed because prepare released the quote reservation");
    assert_eq!(proofs.total_amount().unwrap(), Amount::from(16));
    mint.stop().await.unwrap();
}

/// Pausing v3 mint preparation at its quote status lookup and completing a
/// concurrent public `check_mint_quote_status` must not orphan the reservation
/// or cause an optimistic-lock failure when preparation resumes (R4-4).
#[tokio::test]
async fn v3_mint_preparation_survives_concurrent_status_check() {
    use std::sync::Arc;

    use cdk::nuts::{CurrencyUnit, MintQuoteState, PaymentMethod};
    use cdk::wallet::WalletBuilder;
    use cdk_integration_tests::direct_connection::DirectMintConnection;
    use tokio::sync::Notify;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
        .parse()
        .unwrap();
    let db = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
    let setup_wallet = WalletBuilder::new()
        .mint_url(mint_url.clone())
        .unit(CurrencyUnit::Sat)
        .seed([91; 64])
        .localstore(db.clone())
        .shared_client(Arc::new(DirectMintConnection::new(mint.clone())))
        .use_http_subscription()
        .build()
        .unwrap();

    let quote = setup_wallet
        .mint_quote(PaymentMethod::BOLT11, Some(Amount::from(16)), None, None)
        .await
        .unwrap();
    for _ in 0..50 {
        let status = setup_wallet
            .check_mint_quote_status(&quote.id)
            .await
            .unwrap();
        if status.state == MintQuoteState::Paid {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let paused_connector = Arc::new(
        DirectMintConnection::new(mint.clone())
            .with_mint_quote_status_pause_once(Arc::clone(&entered), Arc::clone(&release)),
    );
    let wallet = Arc::new(
        WalletBuilder::new()
            .mint_url(mint_url)
            .unit(CurrencyUnit::Sat)
            .seed([91; 64])
            .localstore(db)
            .shared_client(paused_connector)
            .use_http_subscription()
            .build()
            .unwrap(),
    );

    let mint_wallet = Arc::clone(&wallet);
    let quote_id = quote.id.clone();
    let mint_task = tokio::spawn(async move {
        mint_wallet
            .mint(&quote_id, cdk::amount::SplitTarget::None, None)
            .await
    });

    // Wait until preparation is paused inside `get_mint_quote_status`.
    entered.notified().await;

    // Complete a concurrent public status check while preparation is paused.
    let status = wallet
        .check_mint_quote_status(&quote.id)
        .await
        .expect("concurrent status check should succeed");
    assert_eq!(status.state, MintQuoteState::Paid);

    // Resume mint preparation and verify issuance completes cleanly.
    release.notify_one();
    let proofs = mint_task
        .await
        .expect("mint task should not panic")
        .expect("mint preparation must survive concurrent status check");
    assert_eq!(proofs.total_amount().unwrap(), Amount::from(16));
    mint.stop().await.unwrap();
}

/// An unspendable receiver-keyed v3 proof (e.g. left `Unspent` after a
/// cancelled explicit melt whose external key is absent) must not win selection
/// over an equally sized spendable seed-derived proof in send or automatic melt
/// (R4-5).
#[tokio::test]
async fn v3_unspendable_external_proof_does_not_block_send_or_melt() {
    use cdk::nuts::{PaymentMethod, SecretKey};
    use cdk::wallet::{MeltPrepareOptions, SendOptions};
    use cdk_fake_wallet::create_fake_invoice;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let alice = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let bob = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let carol = create_test_wallet_for_mint(mint.clone()).await.unwrap();

    // Give Alice an external receiver-keyed 16 sat proof via a cancelled
    // explicit melt, and also two spendable 16 sat seed-derived proofs.
    fund_wallet(
        &alice,
        32,
        Some(cdk::amount::SplitTarget::Values(vec![
            Amount::from(16),
            Amount::from(16),
        ])),
    )
    .await
    .unwrap();
    fund_wallet(
        &bob,
        16,
        Some(cdk::amount::SplitTarget::Values(vec![Amount::from(16)])),
    )
    .await
    .unwrap();

    let external_receiver_key = SecretKey::generate();
    let locked_token = bob
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(cdk::nuts::nut18::NutrootOption {
                    k: external_receiver_key.public_key(),
                    l: None,
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .confirm(None)
        .await
        .unwrap();
    let keysets: Vec<cdk::nuts::KeySetInfo> = bob
        .keysets(Default::default())
        .await
        .unwrap()
        .iter()
        .map(|ks| cdk::nuts::KeySetInfo {
            id: ks.id,
            unit: ks.unit.clone(),
            active: ks.active.unwrap_or(true),
            input_fee_ppk: ks.input_fee_ppk,
            final_expiry: ks.final_expiry,
            hybrid: None,
        })
        .collect();
    let locked_proofs = locked_token.proofs(&keysets).unwrap();
    assert_eq!(locked_proofs.len(), 1);
    let unspendable_y = locked_proofs[0].y().unwrap();

    // Explicit melt prepare + cancel leaves the receiver-keyed proof Unspent
    // in Alice's DB without storing `external_receiver_key`.
    let melt_quote_for_cancel = alice
        .melt_quote(
            PaymentMethod::BOLT11,
            create_fake_invoice(10_000, String::new()).to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let prepared_cancel = alice
        .prepare_melt_proofs_with_options(
            &melt_quote_for_cancel.id,
            locked_proofs,
            MeltPrepareOptions {
                signing_keys: vec![external_receiver_key],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    prepared_cancel.cancel().await.unwrap();

    // 1. Send 16 sat without the external key: must skip the unspendable proof
    //    and spend one of Alice's seed-derived 16 sat proofs.
    let sent = alice
        .prepare_send(Amount::from(16), SendOptions::default())
        .await
        .expect("send must skip unspendable external v3 proof")
        .confirm(None)
        .await
        .expect("confirm send using seed-derived proof");
    assert_eq!(
        carol
            .receive(&sent.to_string(), ReceiveOptions::default())
            .await
            .unwrap(),
        Amount::from(16)
    );

    // 2. Automatic melt 10 sat without the external key: must skip the
    //    unspendable 16 sat proof and spend Alice's remaining seed-derived 16 sat proof.
    let melt_quote = alice
        .melt_quote(
            PaymentMethod::BOLT11,
            create_fake_invoice(10_000, String::new()).to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let melted = alice
        .prepare_melt(&melt_quote.id, std::collections::HashMap::new())
        .await
        .expect("automatic melt must skip unspendable external v3 proof")
        .confirm()
        .await
        .expect("confirm automatic melt using seed-derived proof");
    assert_eq!(melted.amount(), Amount::from(10));

    // Unspendable external proof remains Unspent in Alice's localstore.
    let remaining = alice
        .localstore
        .get_proofs_by_ys(vec![unspendable_y])
        .await
        .unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].state, State::Unspent);

    mint.stop().await.unwrap();
}

/// If a Nutroot send's swap times out while the mint has not yet committed
/// `PENDING` (so `/v1/checkstate` still snapshots `UNSPENT`), an early recovery
/// pass MUST skip and preserve the child swap's non-seed-derived
/// `pending_outputs` and parent send saga. Once the mint commits the original
/// swap, a subsequent recovery pass exposes the redeemable Nutroot token (R4-1).
#[tokio::test]
async fn v3_nutroot_send_recovery_preserves_pending_outputs_across_mint_commit_barrier() {
    use std::sync::Arc;

    use cdk::cdk_database::WalletDatabase;
    use cdk::nuts::{CurrencyUnit, SecretKey};
    use cdk::wallet::{ReceiveOptions, SendOptions, WalletBuilder};
    use cdk_integration_tests::direct_connection::DirectMintConnection;
    use tokio::sync::Notify;

    let mint = create_and_start_v3_test_mint().await.unwrap();
    let mint_url: cdk::mint_url::MintUrl = mint.mint_info().await.unwrap().urls.unwrap()[0]
        .parse()
        .unwrap();
    let db = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
    let normal_wallet = WalletBuilder::new()
        .mint_url(mint_url.clone())
        .unit(CurrencyUnit::Sat)
        .seed([93; 64])
        .localstore(db.clone())
        .shared_client(Arc::new(DirectMintConnection::new(mint.clone())))
        .use_http_subscription()
        .build()
        .unwrap();
    fund_wallet(&normal_wallet, 32, None).await.unwrap();

    let receiver = create_test_wallet_for_mint(mint.clone()).await.unwrap();
    let receiver_key = SecretKey::generate();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let completed = Arc::new(Notify::new());
    let barrier_connector = Arc::new(
        DirectMintConnection::new(mint.clone()).with_swap_in_flight_barrier(
            Arc::clone(&entered),
            Arc::clone(&release),
            Arc::clone(&completed),
        ),
    );
    let wallet = WalletBuilder::new()
        .mint_url(mint_url)
        .unit(CurrencyUnit::Sat)
        .seed([93; 64])
        .localstore(db.clone())
        .shared_client(barrier_connector)
        .use_http_subscription()
        .build()
        .unwrap();

    let prepared = wallet
        .prepare_send(
            Amount::from(16),
            SendOptions {
                nutroot: Some(cdk::nuts::nut18::NutrootOption {
                    k: receiver_key.public_key(),
                    l: None,
                    b: None,
                }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let send_op_id = prepared.operation_id();

    // First confirm times out while swap is paused before mint commit.
    assert!(prepared.confirm(None).await.is_err());
    entered.notified().await;

    // First recovery pass: replay times out ambiguously and real mint still
    // reports inputs UNSPENT -> MUST skip without compensating!
    let report1 = wallet.recover_incomplete_sagas().await.unwrap();
    assert_eq!(
        report1.compensated, 0,
        "must not compensate while swap may commit"
    );
    assert_eq!(
        report1.skipped, 2,
        "both child swap and parent send must skip"
    );
    assert!(db.get_saga(&send_op_id).await.unwrap().is_some());

    // Release the barrier so the real mint commits the original swap.
    release.notify_one();
    completed.notified().await;

    // Second recovery pass replays against NUT-19 cache and promotes the parent
    // send to TokenCreated with the original Nutroot-locked token.
    let report2 = wallet.recover_incomplete_sagas().await.unwrap();
    assert!(report2.recovered >= 1);
    assert_eq!(report2.compensated, 0);

    let pending_token = wallet
        .get_pending_send_token(send_op_id)
        .await
        .unwrap()
        .expect("recovered Nutroot send token must be available");
    let received = receiver
        .receive(
            &pending_token.to_string(),
            ReceiveOptions {
                signing_keys: vec![receiver_key],
                ..Default::default()
            },
        )
        .await
        .expect("receiver must redeem recovered Nutroot token");
    assert_eq!(received, Amount::from(16));
    mint.stop().await.unwrap();
}
