use std::sync::Arc;

use cdk_common::database::WalletDatabase;
use cdk_common::nut00::SpendInfo;
use cdk_common::nutxx::{Delegate, DelegateFor, Settings};
use cdk_common::{CurrencyUnit, MintInfo};

use super::*;
use crate::mint::MintServer;
use crate::test_helpers::mint::{create_test_mint, mint_v3_test_proofs};
use crate::wallet::test_utils::MockMintConnector;
use crate::wallet::WalletBuilder;

async fn v3_mint() -> Arc<crate::Mint> {
    let mint = create_test_mint().await.expect("test mint");
    mint.rotate_keyset_by_version(
        CurrencyUnit::Sat,
        (0..32).map(|i| 1_u64 << i).collect(),
        0,
        KeySetVersion::Version02,
        None,
    )
    .await
    .expect("active v3 keyset");
    mint
}

fn settings() -> Settings {
    Settings {
        supported: true,
        reserves: None,
        delegates: vec![],
        firehose: None,
        delegate_for: vec![],
    }
}

#[tokio::test]
async fn recovery_uses_the_accepting_mint_and_preserves_original_keyset_ownership() {
    for delegate_first in [false, true] {
        let bob = v3_mint().await;
        let dave = v3_mint().await;
        let bob_url = "https://issuer.example"
            .parse::<cdk_common::mint_url::MintUrl>()
            .unwrap();
        let dave_url = "https://delegate.example"
            .parse::<cdk_common::mint_url::MintUrl>()
            .unwrap();
        let bob_id = bob.get_active_keysets()[&CurrencyUnit::Sat];
        let dave_id = dave.get_active_keysets()[&CurrencyUnit::Sat];
        let original_keyset = bob.keyset_pubkeys(&bob_id).unwrap().keysets.remove(0);
        let mut dave_keyset = dave.keyset_pubkeys(&dave_id).unwrap().keysets.remove(0);
        dave_keyset.active = Some(true);

        let bob_client = Arc::new(MockMintConnector::new());
        let dave_client = Arc::new(MockMintConnector::new());
        let db = Arc::new(cdk_sqlite::wallet::memory::empty().await.unwrap());
        let mut bob_info = MintInfo::default();
        let mut primary = settings();
        primary.delegates.push(Delegate {
            mint_url: dave_url.clone(),
            pubkey: "00".repeat(32),
            delay: 12,
        });
        bob_info.nuts.nutxx = Some(primary);
        let mut dave_info = MintInfo::default();
        let mut delegate = settings();
        delegate.delegate_for.push(DelegateFor {
            mint_url: bob_url.clone(),
            keysets: vec![bob_id],
        });
        dave_info.nuts.nutxx = Some(delegate);
        bob_client.set_mint_info_response(Ok(bob_info));
        dave_client.set_mint_info_response(Ok(dave_info));
        let mut bob_keyset = original_keyset.clone();
        bob_keyset.active = Some(true);
        bob_client.set_active_keyset(bob_keyset);
        dave_client.set_active_keyset(dave_keyset);

        let issuer = WalletBuilder::new()
            .mint_url(bob_url.clone())
            .unit(CurrencyUnit::Sat)
            .localstore(db.clone())
            .seed([1; 64])
            .shared_client(bob_client.clone())
            .build()
            .unwrap();
        let delegate = || {
            WalletBuilder::new()
                .mint_url(dave_url.clone())
                .unit(CurrencyUnit::Sat)
                .localstore(db.clone())
                .seed([1; 64])
                .shared_client(dave_client.clone())
                .build()
                .unwrap()
        };
        let wallet = delegate();
        let order = if delegate_first {
            [&wallet, &issuer]
        } else {
            [&issuer, &wallet]
        };
        for wallet in order {
            wallet.fetch_mint_info().await.unwrap();
        }
        bob_client.set_keysets_unavailable(true);

        let (mut proofs, keys) = mint_v3_test_proofs(&bob, 4.into()).await.unwrap();
        for proof in &mut proofs {
            proof.spend_info = Some(SpendInfo::bearer(
                keys[&proof.secret.v3_point().unwrap()].clone(),
            ));
        }
        let token = Token::new(bob_url.clone(), proofs.clone(), None, CurrencyUnit::Sat);
        let y = proofs[0].y().unwrap();
        let reply = |y, state| {
            dave_client
                .delegation_check_response
                .lock()
                .unwrap()
                .replace(Ok(DelegationCheckStateResponse {
                    states: vec![DelegationProofState { y, state }],
                }));
        };
        assert!(matches!(
            wallet
                .prepare_delegated_payment(
                    &issuer,
                    &token,
                    DelegatedPayment::Swap,
                    &ReceiveOptions::default()
                )
                .await,
            Err(Error::DelegationInactive)
        ));
        reply(y, State::Unspent);
        let op = wallet
            .prepare_delegated_payment(
                &issuer,
                &token,
                DelegatedPayment::Swap,
                &ReceiveOptions::default(),
            )
            .await
            .unwrap();
        let owned = cdk_common::wallet::ProofInfo::new(
            proofs[0].clone(),
            bob_url.clone(),
            State::Unspent,
            CurrencyUnit::Sat,
        )
        .unwrap();
        // A conflicting saga for the same issuer and proof is rejected even
        // if the original token wasn't stored locally when prepared.
        reply(y, State::Unspent);
        let result = wallet
            .prepare_delegated_payment(
                &issuer,
                &token,
                DelegatedPayment::Swap,
                &ReceiveOptions::default(),
            )
            .await;
        assert!(matches!(
            result,
            Err(Error::Database(
                cdk_common::database::Error::ProofNotUnspent
            ))
        ));
        db.update_proofs(vec![owned], Vec::new()).await.unwrap();
        let saga = db.get_saga(&op).await.unwrap().unwrap();
        assert_eq!(saga.mint_url, dave_url);
        let OperationData::Delegated(data) = saga.data else {
            panic!("delegated saga")
        };
        assert_eq!(data.issuer, bob_url);
        let DelegatedRequest::Swap(request) = data.request else {
            panic!("swap request")
        };
        assert_eq!(request.inputs()[0].keyset_id, bob_id);
        assert_eq!(request.outputs()[0].keyset_id, dave_id);
        assert!(request.inputs()[0].witness.is_some());
        assert_eq!(
            db.get_mint_keysets(bob_url.clone()).await.unwrap().unwrap()[0].id,
            bob_id
        );
        assert_eq!(
            db.get_mint_keysets(dave_url.clone())
                .await
                .unwrap()
                .unwrap()[0]
                .id,
            dave_id
        );
        assert!(matches!(
            issuer.resume_delegated_payment(&op).await,
            Err(Error::IncorrectMint)
        ));

        let empty = RestoreResponse {
            outputs: vec![],
            signatures: vec![],
        };
        dave_client._set_restore_response(Ok(empty.clone()));
        assert!(matches!(
            wallet.resume_delegated_payment(&op).await,
            Err(Error::DelegationInactive)
        ));
        assert!(dave_client.captured_swap_requests().is_empty());
        assert!(db.get_saga(&op).await.unwrap().is_some());

        // Simulate a committed response that the caller never received.
        dave.localstore()
            .enroll_source(&bob_url, "registration", None, &[original_keyset])
            .await
            .unwrap();
        dave.localstore()
            .apply_mirror_events(&bob_url, "registration", &[], true)
            .await
            .unwrap();
        dave.test_recovery_authority
            .write()
            .await
            .insert(bob_url.clone(), ("test-reserve".into(), 4_000));
        let y = proofs[0].y().unwrap();
        reply(y, State::Unspent);
        dave_client._set_restore_response(Ok(empty));
        let committed = dave.process_swap_request(request.clone()).await.unwrap();
        dave_client
            .set_post_swap_response(Err(Error::HttpError(None, "response interrupted".into())));
        assert!(wallet.resume_delegated_payment(&op).await.is_err());
        assert_eq!(
            dave_client.captured_swap_requests(),
            std::slice::from_ref(&request)
        );
        dave.test_recovery_authority.write().await.remove(&bob_url);
        let restored = dave
            .post_restore(cdk_common::RestoreRequest {
                outputs: request.outputs().clone(),
            })
            .await
            .unwrap();
        assert_eq!(restored.signatures, committed.signatures);
        dave_client._set_restore_response(Ok(restored));

        let report = delegate().recover_incomplete_sagas().await.unwrap();
        assert_eq!(report.recovered, 1);
        assert!(db.get_saga(&op).await.unwrap().is_none());
        assert_eq!(
            db.get_proofs_by_ys(vec![y]).await.unwrap()[0].state,
            State::Spent
        );
        assert_eq!(u64::from(delegate().total_balance().await.unwrap()), 4);
        assert!(delegate()
            .recover_incomplete_sagas()
            .await
            .unwrap()
            .is_empty());
        if !delegate_first {
            use cdk_common::MeltQuoteBolt11Request;
            use cdk_fake_wallet::{create_fake_invoice, FakeInvoiceDescription};

            let (mut proofs, keys) = mint_v3_test_proofs(&bob, 8.into()).await.unwrap();
            let y = proofs[0].y().unwrap();
            for proof in &mut proofs {
                proof.spend_info = Some(SpendInfo::bearer(
                    keys[&proof.secret.v3_point().unwrap()].clone(),
                ));
            }
            let token = Token::new(bob_url.clone(), proofs, None, CurrencyUnit::Sat);
            let invoice = create_fake_invoice(
                4000,
                serde_json::to_string(&FakeInvoiceDescription::default()).unwrap(),
            );
            let quote = dave
                .get_melt_quote(
                    MeltQuoteBolt11Request {
                        request: invoice,
                        unit: CurrencyUnit::Sat,
                        options: None,
                    }
                    .into(),
                )
                .await
                .unwrap();
            let id = quote.quote().unwrap().clone();
            let method = PaymentMethod::BOLT11;
            let MeltQuoteResponse::Bolt11(unpaid) = dave
                .check_melt_quote(&id, Some(&method))
                .await
                .unwrap()
                .to_string_id()
            else {
                panic!("expected a BOLT11 quote");
            };
            dave_client.set_melt_quote_status_response(Ok(unpaid.clone()));
            reply(y, State::Unspent);
            let op = wallet
                .prepare_delegated_payment(
                    &issuer,
                    &token,
                    DelegatedPayment::Melt {
                        method: method.clone(),
                        quote_id: id.to_string(),
                        fee_index: None,
                    },
                    &ReceiveOptions::default(),
                )
                .await
                .unwrap();
            let saga = db.get_saga(&op).await.unwrap().unwrap();
            assert_eq!(saga.quote_id.as_deref(), Some(id.to_string().as_str()));
            let OperationData::Delegated(data) = saga.data else {
                panic!("delegated saga");
            };
            let DelegatedRequest::Melt { request, .. } = data.request else {
                panic!("melt request");
            };
            let blanks = request.outputs().as_ref().unwrap().clone();

            dave.test_recovery_authority
                .write()
                .await
                .insert(bob_url.clone(), ("test-reserve".into(), 12_000));
            let settled = dave
                .melt(&request.clone().try_into().unwrap())
                .await
                .unwrap()
                .await
                .unwrap()
                .to_string_id();
            assert_eq!(settled.state(), MeltQuoteState::Paid);
            dave_client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            dave_client.set_melt_quote_status_response(Ok(unpaid));
            reply(y, State::Unspent);
            dave_client
                .set_post_melt_response(Err(Error::HttpError(None, "response interrupted".into())));
            assert!(wallet.resume_delegated_payment(&op).await.is_err());
            assert_eq!(
                dave_client.last_post_melt_request(),
                Some((method, request))
            );

            let MeltQuoteResponse::Bolt11(paid) = settled else {
                panic!("expected a BOLT11 quote");
            };
            let restored = dave
                .post_restore(cdk_common::RestoreRequest { outputs: blanks })
                .await
                .unwrap();
            assert_eq!(Some(&restored.signatures), paid.change.as_ref());
            let change = Amount::try_sum(restored.signatures.iter().map(|sig| sig.amount)).unwrap();
            dave.test_recovery_authority.write().await.remove(&bob_url);
            dave_client._set_restore_response(Ok(restored));
            dave_client.set_melt_quote_status_response(Ok(paid.clone()));
            reply(y, State::Pending);
            assert!(!wallet.resume_delegated_payment(&op).await.unwrap());
            assert!(db.get_saga(&op).await.unwrap().is_some());
            dave_client._set_restore_response(Ok(RestoreResponse {
                outputs: vec![],
                signatures: vec![],
            }));
            dave_client.set_melt_quote_status_response(Ok(paid));
            reply(y, State::Spent);
            let report = delegate().recover_incomplete_sagas().await.unwrap();
            assert_eq!(report.recovered, 1);
            assert!(db.get_saga(&op).await.unwrap().is_none());
            assert_eq!(
                delegate().total_balance().await.unwrap(),
                Amount::from(4).checked_add(change).unwrap()
            );
        }
    }
}
