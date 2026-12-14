//! Mint and melt quote status quorums, and melt change recovery from status.

use super::*;

#[test]
fn mint_quote_status_quorum_ignores_member_update_times() {
    let mut first = mint_quote_status_response_for("mint-quote", MintQuoteState::Paid);
    let mut second = first.clone();
    first.updated_at = 100;
    second.updated_at = 101;
    let responses = vec![
        (member_id(1), MintQuoteResponse::Bolt11(first)),
        (member_id(2), MintQuoteResponse::Bolt11(second)),
    ];

    assert!(
        select_threshold_mint_quote_status(&responses, 2).is_some(),
        "responses that differ only in updated_at must form one quorum"
    );
}

#[tokio::test]
async fn federated_mint_connector_rejects_single_member_batch_mint_quote_status() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let statuses = vec![
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "mint-quote-1",
            MintQuoteState::Paid,
        )),
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "mint-quote-2",
            MintQuoteState::Unpaid,
        )),
    ];
    let mut connectors = BTreeMap::new();

    let lone_member = MockMintConnector::new();
    lone_member.set_active_keyset(advertised.clone());
    lone_member.set_batch_mint_quote_status_response(Ok(statuses));
    connectors.insert(
        member_id(1),
        Arc::new(lone_member) as Arc<dyn MintConnector + Send + Sync>,
    );

    for member_id in [member_id(2), member_id(3)] {
        let connector = MockMintConnector::new();
        connector.set_active_keyset(advertised.clone());
        connector.set_batch_mint_quote_status_response(Err(crate::Error::UnknownQuote));
        connectors.insert(
            member_id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let error = connector
        .post_batch_check_mint_quote_status(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            BatchCheckMintQuoteRequest {
                quotes: vec!["mint-quote-1".to_string(), "mint-quote-2".to_string()],
            },
        )
        .await
        .expect_err("one member must not decide batch mint quote status");

    assert!(matches!(error, crate::Error::InvalidMintResponse(_)));
}

#[tokio::test]
async fn federated_mint_connector_uses_threshold_melt_quote_status() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let status = match melt_response_without_change() {
        MeltQuoteResponse::Bolt11(response) => response,
        _ => panic!("expected bolt11 melt response"),
    };
    let mut connectors = BTreeMap::new();

    let failing_member = MockMintConnector::new();
    failing_member.set_active_keyset(advertised.clone());
    failing_member.set_melt_quote_status_response(Err(crate::Error::Custom(
        "first member unavailable".to_string(),
    )));
    connectors.insert(
        member_id(1),
        Arc::new(failing_member) as Arc<dyn MintConnector + Send + Sync>,
    );

    for member_id in [member_id(2), member_id(3)] {
        let connector = MockMintConnector::new();
        connector.set_active_keyset(advertised.clone());
        connector.set_melt_quote_status_response(Ok(status.clone()));
        connectors.insert(
            member_id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect("melt quote status");

    assert_eq!(response.state(), MeltQuoteState::Paid);
    assert!(response.change().is_none());
}

#[tokio::test]
async fn federated_mint_connector_waits_for_matching_melt_quote_status_quorum() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let mut connectors = BTreeMap::new();

    let stale_member = MockMintConnector::new();
    stale_member.set_active_keyset(advertised.clone());
    stale_member.set_melt_quote_status_response(Ok(melt_response_without_change_with_state(
        MeltQuoteState::Pending,
    )));
    connectors.insert(
        member_id(1),
        Arc::new(stale_member) as Arc<dyn MintConnector + Send + Sync>,
    );

    for member_id in [member_id(2), member_id(3)] {
        let connector = MockMintConnector::new();
        connector.set_active_keyset(advertised.clone());
        connector.set_melt_quote_status_response(Ok(melt_response_without_change_with_state(
            MeltQuoteState::Paid,
        )));
        connectors.insert(
            member_id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect("melt quote status");

    assert_eq!(response.state(), MeltQuoteState::Paid);
    assert!(response.change().is_none());
}

#[tokio::test]
async fn federated_mint_connector_accepts_melt_quote_status_expiry_skew() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let mut connectors = BTreeMap::new();

    for (member_id, expiry) in [(member_id(1), 40), (member_id(2), 42), (member_id(3), 45)] {
        let connector = MockMintConnector::new();
        connector.set_active_keyset(advertised.clone());
        let mut response = melt_response_without_change_with_state(MeltQuoteState::Unpaid);
        response.expiry = expiry;
        connector.set_melt_quote_status_response(Ok(response));
        connectors.insert(
            member_id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect("melt quote status");

    assert_eq!(response.state(), MeltQuoteState::Unpaid);
    assert!(response.change().is_none());
}

#[tokio::test]
async fn federated_mint_connector_prefers_pending_over_unpaid_on_split_melt_status() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let mut connectors = BTreeMap::new();

    for id in [member_id(1), member_id(2)] {
        let connector = MockMintConnector::new();
        connector.set_active_keyset(advertised.clone());
        connector.set_melt_quote_status_response(Ok(melt_response_without_change_with_state(
            MeltQuoteState::Pending,
        )));
        connectors.insert(
            id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }
    let unpaid_member = MockMintConnector::new();
    unpaid_member.set_active_keyset(advertised);
    unpaid_member.set_melt_quote_status_response(Ok(melt_response_without_change_with_state(
        MeltQuoteState::Unpaid,
    )));
    connectors.insert(
        member_id(3),
        Arc::new(unpaid_member) as Arc<dyn MintConnector + Send + Sync>,
    );

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect("melt quote status");

    assert_eq!(response.state(), MeltQuoteState::Pending);
}

#[tokio::test]
async fn rebuilt_federated_connector_omits_unverified_melt_status_change_shares() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let keyset = &bundle.public_config.keysets[0];
    let wrong_change_outputs =
        blinded_change_outputs_for_keyset(keyset, b"wrong restarted melt change outputs");
    let connectors = [member_id(1), member_id(2), member_id(3)]
        .into_iter()
        .map(|member_id| {
            let connector = MockMintConnector::new();
            connector.set_active_keyset(advertised.clone());
            let status = match melt_response(&bundle, member_id, &wrong_change_outputs) {
                MeltQuoteResponse::Bolt11(response) => response,
                _ => panic!("expected bolt11 melt response"),
            };
            connector.set_melt_quote_status_response(Ok(status));
            (
                member_id,
                Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
            )
        })
        .collect();

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect("melt quote status");

    assert_eq!(response.state(), MeltQuoteState::Paid);
    assert!(
        response.change().is_none(),
        "a rebuilt connector must not return shares it cannot bind to the original outputs"
    );
}

#[tokio::test]
async fn federated_melt_status_recovery_ignores_malformed_change_share() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let change_outputs = blinded_change_outputs(&bundle);
    let mut connectors = BTreeMap::new();
    for id in [member_id(1), member_id(2), member_id(3)] {
        let connector = MockMintConnector::new();
        set_member_advertisement_with_keyset(&connector, &bundle, id, advertised.clone());
        connector.set_post_melt_response(Ok(melt_response(&bundle, id, &change_outputs)));
        let mut status = match melt_response(&bundle, id, &change_outputs) {
            MeltQuoteResponse::Bolt11(response) => response,
            _ => panic!("expected bolt11 melt response"),
        };
        if id == member_id(3) {
            // The Byzantine member returns matching status metadata with a
            // malformed `c` on every change signature (wrong key kind: it
            // cannot even be parsed as a BLS share).
            for signature in status
                .change
                .iter_mut()
                .flat_map(|change| change.iter_mut())
            {
                signature.c = PublicKey::from_hex(
                    "0204bbffa045f28ec836117a29ea0a00d77f1d692e38cf94f72a5145bfda6d8f41",
                )
                .expect("secp256k1 public key");
            }
        }
        connector.set_melt_quote_status_response(Ok(status));
        connectors.insert(
            id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    connector
        .post_melt(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            MeltRequest::new(
                "melt-quote".to_string(),
                Vec::new(),
                Some(change_outputs.clone()),
            ),
        )
        .await
        .expect("melt response");

    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect(
            "status recovery must ignore the invalid member and aggregate the honest threshold",
        );

    assert_aggregate_response_valid(
        &bundle,
        &signed_change_outputs(&change_outputs),
        &MintResponse {
            signatures: response.change().cloned().expect("change signatures"),
        },
    );
}

#[tokio::test]
async fn federated_melt_status_recovery_ignores_wrong_change_share() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let change_outputs = blinded_change_outputs(&bundle);
    let mut connectors = BTreeMap::new();
    for id in [member_id(1), member_id(2), member_id(3)] {
        let connector = MockMintConnector::new();
        set_member_advertisement_with_keyset(&connector, &bundle, id, advertised.clone());
        connector.set_post_melt_response(Ok(melt_response(&bundle, id, &change_outputs)));
        let mut status = match melt_response(&bundle, id, &change_outputs) {
            MeltQuoteResponse::Bolt11(response) => response,
            _ => panic!("expected bolt11 melt response"),
        };
        if id == member_id(3) {
            // The Byzantine member returns matching status metadata with a
            // well-formed but wrong `c` on every change signature.
            for signature in status
                .change
                .iter_mut()
                .flat_map(|change| change.iter_mut())
            {
                signature.c = PublicKey::from(BlsG1PublicKey::hash_to_curve(
                    b"byzantine invalid change share".as_slice(),
                ));
            }
        }
        connector.set_melt_quote_status_response(Ok(status));
        connectors.insert(
            id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    connector
        .post_melt(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            MeltRequest::new(
                "melt-quote".to_string(),
                Vec::new(),
                Some(change_outputs.clone()),
            ),
        )
        .await
        .expect("melt response");

    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect(
            "status recovery must ignore the invalid member and aggregate the honest threshold",
        );

    assert_aggregate_response_valid(
        &bundle,
        &signed_change_outputs(&change_outputs),
        &MintResponse {
            signatures: response.change().cloned().expect("change signatures"),
        },
    );
}

#[tokio::test]
async fn federated_mint_connector_rejects_single_member_melt_quote_status() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let status = match melt_response_without_change() {
        MeltQuoteResponse::Bolt11(response) => response,
        _ => panic!("expected bolt11 melt response"),
    };
    let mut connectors = BTreeMap::new();

    let lone_member = MockMintConnector::new();
    lone_member.set_active_keyset(advertised.clone());
    lone_member.set_melt_quote_status_response(Ok(status));
    connectors.insert(
        member_id(1),
        Arc::new(lone_member) as Arc<dyn MintConnector + Send + Sync>,
    );

    for member_id in [member_id(2), member_id(3)] {
        let connector = MockMintConnector::new();
        connector.set_active_keyset(advertised.clone());
        connector.set_melt_quote_status_response(Err(crate::Error::UnknownQuote));
        connectors.insert(
            member_id,
            Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
        );
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let error = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect_err("one member must not decide melt quote status");

    assert!(matches!(error, crate::Error::InvalidMintResponse(_)));
}

#[tokio::test]
async fn federated_mint_connector_aggregates_restore_signature_shares() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let restore_outputs = blinded_change_outputs(&bundle);
    let connectors = [member_id(1), member_id(2), member_id(3)]
        .into_iter()
        .map(|member_id| {
            let connector = MockMintConnector::new();
            set_member_advertisement_with_keyset(
                &connector,
                &bundle,
                member_id,
                advertised.clone(),
            );
            connector._set_restore_response(Ok(restore_response(
                &bundle,
                member_id,
                &restore_outputs,
            )));
            (
                member_id,
                Arc::new(connector) as Arc<dyn MintConnector + Send + Sync>,
            )
        })
        .collect();
    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .post_restore(RestoreRequest {
            outputs: restore_outputs.clone(),
        })
        .await
        .expect("restore response");

    assert_eq!(response.outputs, restore_outputs);
    assert_aggregate_response_valid(
        &bundle,
        &signed_change_outputs(&restore_outputs),
        &MintResponse {
            signatures: response.signatures,
        },
    );
}

#[tokio::test]
async fn federated_melt_change_outputs_evicts_stale_entries_after_cap() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let change_outputs = blinded_change_outputs(&bundle);
    let mut mocks = Vec::new();
    let mut connectors = BTreeMap::new();
    for id in [member_id(1), member_id(2), member_id(3)] {
        let connector = Arc::new(MockMintConnector::new());
        set_member_advertisement_with_keyset(&connector, &bundle, id, advertised.clone());
        let status = match melt_response(&bundle, id, &change_outputs) {
            MeltQuoteResponse::Bolt11(response) => response,
            _ => panic!("expected bolt11 melt response"),
        };
        connector.set_melt_quote_status_response(Ok(status));
        mocks.push((id, Arc::clone(&connector)));
        connectors.insert(id, connector as Arc<dyn MintConnector + Send + Sync>);
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");

    // Perform 1,024 melts with change outputs (reaching the retention cap).
    let cap = crate::wallet::federation::FEDERATION_MAX_RETAINED_MELT_CHANGE_QUOTES;
    for i in 0..cap {
        for (_, mock) in &mocks {
            mock.set_post_melt_response(Ok(melt_response_without_change()));
        }
        connector
            .post_melt(
                &PaymentMethod::Known(KnownMethod::Bolt11),
                MeltRequest::new(
                    format!("melt-quote-{i}"),
                    Vec::new(),
                    Some(change_outputs.clone()),
                ),
            )
            .await
            .expect("melt response");
    }

    // The 1,025th melt must NOT be silently dropped from melt_change_outputs.
    let newest_quote = format!("melt-quote-{cap}");
    for (_, mock) in &mocks {
        mock.set_post_melt_response(Ok(melt_response_without_change()));
    }
    connector
        .post_melt(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            MeltRequest::new(
                newest_quote.clone(),
                Vec::new(),
                Some(change_outputs.clone()),
            ),
        )
        .await
        .expect("1025th melt response");

    let status = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), &newest_quote)
        .await
        .expect("status for 1025th melt");
    assert!(
        status.change().is_some(),
        "newest melt quote must retain change outputs for verified status aggregation after >1024 melts"
    );
    assert_aggregate_response_valid(
        &bundle,
        &signed_change_outputs(&change_outputs),
        &MintResponse {
            signatures: status.change().cloned().expect("change signatures"),
        },
    );
}

#[tokio::test]
async fn federated_batch_mint_quote_status_ignores_fast_malformed_member() {
    let bundle = threshold_four_bundle();
    let advertised = advertised_keyset(&bundle);
    let expected = vec![
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "batch-quote-1",
            MintQuoteState::Paid,
        )),
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "batch-quote-2",
            MintQuoteState::Unpaid,
        )),
    ];
    let mut connectors = BTreeMap::new();

    for id in [member_id(1), member_id(2), member_id(3), member_id(4)] {
        let mock = MockMintConnector::new();
        mock.set_active_keyset(advertised.clone());
        if id == member_id(1) {
            // Fast Byzantine member returns wrong-length batch response.
            mock.set_batch_mint_quote_status_response(Ok(expected[0..1].to_vec()));
        } else {
            mock.set_batch_mint_quote_status_response(Ok(expected.clone()));
        }
        let member_connector: Arc<dyn MintConnector + Send + Sync> = if id == member_id(4) {
            Arc::new(DelayedMemberConnector::new(
                Arc::new(mock),
                Duration::from_millis(40),
            ))
        } else {
            Arc::new(mock)
        };
        connectors.insert(id, member_connector);
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .post_batch_check_mint_quote_status(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            BatchCheckMintQuoteRequest {
                quotes: vec!["batch-quote-1".to_string(), "batch-quote-2".to_string()],
            },
        )
        .await
        .expect("honest threshold must succeed despite one fast malformed batch status response");

    assert_eq!(response.len(), 2);
}

#[tokio::test]
async fn federated_batch_mint_quote_status_waits_for_matching_view_quorum() {
    let bundle = threshold_four_bundle();
    let advertised = advertised_keyset(&bundle);
    let expected = vec![
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "batch-view-1",
            MintQuoteState::Paid,
        )),
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "batch-view-2",
            MintQuoteState::Paid,
        )),
    ];
    let mismatched = vec![
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "batch-view-1",
            MintQuoteState::Unpaid,
        )),
        MintQuoteResponse::Bolt11(mint_quote_status_response_for(
            "batch-view-2",
            MintQuoteState::Unpaid,
        )),
    ];
    let mut connectors = BTreeMap::new();

    for id in [member_id(1), member_id(2), member_id(3), member_id(4)] {
        let mock = MockMintConnector::new();
        mock.set_active_keyset(advertised.clone());
        if id == member_id(1) {
            mock.set_batch_mint_quote_status_response(Ok(mismatched.clone()));
        } else {
            mock.set_batch_mint_quote_status_response(Ok(expected.clone()));
        }
        let member_connector: Arc<dyn MintConnector + Send + Sync> = if id == member_id(4) {
            Arc::new(DelayedMemberConnector::new(
                Arc::new(mock),
                Duration::from_millis(40),
            ))
        } else {
            Arc::new(mock)
        };
        connectors.insert(id, member_connector);
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    let response = connector
        .post_batch_check_mint_quote_status(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            BatchCheckMintQuoteRequest {
                quotes: vec!["batch-view-1".to_string(), "batch-view-2".to_string()],
            },
        )
        .await
        .expect("honest threshold must succeed despite one fast mismatched batch status view");

    assert_eq!(response.len(), 2);
}

#[tokio::test]
async fn federated_melt_quote_status_waits_past_fast_invalid_change_share() {
    let bundle = threshold_four_bundle();
    let advertised = advertised_keyset(&bundle);
    let change_outputs = blinded_change_outputs(&bundle);
    let mut connectors = BTreeMap::new();

    for id in [member_id(1), member_id(2), member_id(3), member_id(4)] {
        let mock = MockMintConnector::new();
        set_member_advertisement_with_keyset(&mock, &bundle, id, advertised.clone());
        mock.set_post_melt_response(Ok(MeltQuoteResponse::Bolt11(
            melt_response_without_change_with_state(MeltQuoteState::Pending),
        )));
        let mut status = match melt_response(&bundle, id, &change_outputs) {
            MeltQuoteResponse::Bolt11(response) => response,
            _ => panic!("expected bolt11 melt response"),
        };
        if id == member_id(1) {
            // Fast Byzantine member returns matching Paid metadata with invalid BLS share.
            for signature in status
                .change
                .iter_mut()
                .flat_map(|change| change.iter_mut())
            {
                signature.c = PublicKey::from(BlsG1PublicKey::hash_to_curve(
                    b"fast byzantine invalid change share".as_slice(),
                ));
            }
        }
        mock.set_melt_quote_status_response(Ok(status));
        let member_connector: Arc<dyn MintConnector + Send + Sync> = if id == member_id(4) {
            Arc::new(DelayedMemberConnector::new(
                Arc::new(mock),
                Duration::from_millis(40),
            ))
        } else {
            Arc::new(mock)
        };
        connectors.insert(id, member_connector);
    }

    let connector = FederatedMintConnector::new(bundle.public_config.clone(), connectors)
        .expect("federated mint connector");
    // Prime melt_change_outputs via a pending post_melt.
    let pending = connector
        .post_melt(
            &PaymentMethod::Known(KnownMethod::Bolt11),
            MeltRequest::new(
                "melt-quote".to_string(),
                Vec::new(),
                Some(change_outputs.clone()),
            ),
        )
        .await
        .expect("pending melt response");
    assert_eq!(pending.state(), MeltQuoteState::Pending);

    // M1 (Byzantine) + M2 + M3 reply immediately; M4 arrives after 40ms.
    // Fanout must verify BLS shares before stopping so M4 is awaited.
    let response = connector
        .get_melt_quote_status(PaymentMethod::Known(KnownMethod::Bolt11), "melt-quote")
        .await
        .expect("melt quote status must wait for valid threshold BLS change shares");

    assert_aggregate_response_valid(
        &bundle,
        &signed_change_outputs(&change_outputs),
        &MintResponse {
            signatures: response.change().cloned().expect("change signatures"),
        },
    );
}

#[tokio::test]
async fn create_mint_quote_rejects_single_member_spoofed_invoice_and_falls_back() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let q1 = QuoteId::new();
    let q2 = QuoteId::new();
    let honest_q1 = bolt11_quote_response(&q1, 3);
    let mut spoofed_q1 = honest_q1.clone();
    if let MintQuoteResponse::Bolt11(ref mut resp) = spoofed_q1 {
        resp.request = "lnbc30n1attacker_spoofed_invoice".to_string();
    }
    let honest_q2 = bolt11_quote_response(&q2, 3);

    let mut connectors = BTreeMap::new();
    let m1 = MockMintConnector::new();
    m1.set_active_keyset(advertised.clone());
    m1.set_post_mint_quote_response(Ok(spoofed_q1));
    push_mint_quote_status_from_response(&m1, &honest_q1);
    push_mint_quote_status_from_response(&m1, &honest_q2);
    connectors.insert(
        member_id(1),
        Arc::new(m1) as Arc<dyn MintConnector + Send + Sync>,
    );

    let m2 = MockMintConnector::new();
    m2.set_active_keyset(advertised.clone());
    m2.set_post_mint_quote_response(Ok(honest_q2.clone()));
    push_mint_quote_status_from_response(&m2, &honest_q1);
    push_mint_quote_status_from_response(&m2, &honest_q2);
    connectors.insert(
        member_id(2),
        Arc::new(m2) as Arc<dyn MintConnector + Send + Sync>,
    );

    let m3 = MockMintConnector::new();
    m3.set_active_keyset(advertised);
    push_mint_quote_status_from_response(&m3, &honest_q1);
    push_mint_quote_status_from_response(&m3, &honest_q2);
    connectors.insert(
        member_id(3),
        Arc::new(m3) as Arc<dyn MintConnector + Send + Sync>,
    );

    let connector = FederatedMintConnector::new_with_config(
        bundle.public_config.clone(),
        connectors,
        FederatedMintConnectorConfig {
            quote_visibility_attempts: 1,
            ..FederatedMintConnectorConfig::default()
        },
    )
    .expect("federated mint connector");

    let created = connector
        .post_mint_quote(bolt11_quote_request(3))
        .await
        .expect("fallback to honest coordinator must succeed");
    assert_ne!(
        created.request(),
        "lnbc30n1attacker_spoofed_invoice",
        "wallet must NEVER return a single member's spoofed invoice"
    );
    assert_eq!(created.quote(), honest_q2.quote());
    assert_eq!(created.request(), honest_q2.request());
}

#[tokio::test]
async fn create_melt_quote_rejects_single_member_spoofed_terms_and_falls_back() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let honest = melt_quote_create_response();
    let honest_status = melt_quote_status_from_create_response(&honest);
    let mut spoofed = honest.clone();
    if let MeltQuoteCreateResponse::Bolt11(ref mut resp) = spoofed {
        resp.amount = Amount::from(999_999);
        resp.fee_reserve = Amount::from(888_888);
    }

    let mut connectors = BTreeMap::new();
    let m1 = MockMintConnector::new();
    m1.set_active_keyset(advertised.clone());
    m1.set_post_melt_quote_response(Ok(spoofed));
    m1.push_melt_quote_status_response(Ok(honest_status.clone()));
    m1.push_melt_quote_status_response(Ok(honest_status.clone()));
    connectors.insert(
        member_id(1),
        Arc::new(m1) as Arc<dyn MintConnector + Send + Sync>,
    );

    let m2 = MockMintConnector::new();
    m2.set_active_keyset(advertised.clone());
    m2.set_post_melt_quote_response(Ok(honest.clone()));
    m2.push_melt_quote_status_response(Ok(honest_status.clone()));
    m2.push_melt_quote_status_response(Ok(honest_status.clone()));
    connectors.insert(
        member_id(2),
        Arc::new(m2) as Arc<dyn MintConnector + Send + Sync>,
    );

    let m3 = MockMintConnector::new();
    m3.set_active_keyset(advertised);
    m3.push_melt_quote_status_response(Ok(honest_status.clone()));
    m3.push_melt_quote_status_response(Ok(honest_status));
    connectors.insert(
        member_id(3),
        Arc::new(m3) as Arc<dyn MintConnector + Send + Sync>,
    );

    let connector = FederatedMintConnector::new_with_config(
        bundle.public_config.clone(),
        connectors,
        FederatedMintConnectorConfig {
            quote_visibility_attempts: 1,
            ..FederatedMintConnectorConfig::default()
        },
    )
    .expect("federated mint connector");

    let created = connector
        .post_melt_quote(bolt11_melt_quote_request())
        .await
        .expect("fallback to honest coordinator must succeed");
    assert_melt_quote_matches_expected(&created, &honest);
}

#[tokio::test]
async fn create_mint_quote_falls_back_when_coordinator_returns_invisible_fake_quote() {
    let bundle = threshold_bundle();
    let advertised = advertised_keyset(&bundle);
    let fake_id = QuoteId::new();
    let honest_id = QuoteId::new();
    let fake_quote = bolt11_quote_response(&fake_id, 3);
    let honest_quote = bolt11_quote_response(&honest_id, 3);

    let mut connectors = BTreeMap::new();
    let m1 = MockMintConnector::new();
    m1.set_active_keyset(advertised.clone());
    m1.set_post_mint_quote_response(Ok(fake_quote.clone()));
    push_mint_quote_status_from_response(&m1, &fake_quote);
    push_mint_quote_status_from_response(&m1, &honest_quote);
    connectors.insert(
        member_id(1),
        Arc::new(m1) as Arc<dyn MintConnector + Send + Sync>,
    );

    let m2 = MockMintConnector::new();
    m2.set_active_keyset(advertised.clone());
    m2.set_post_mint_quote_response(Ok(honest_quote.clone()));
    m2.push_mint_quote_status_response(Err(crate::Error::UnknownQuote));
    push_mint_quote_status_from_response(&m2, &honest_quote);
    connectors.insert(
        member_id(2),
        Arc::new(m2) as Arc<dyn MintConnector + Send + Sync>,
    );

    let m3 = MockMintConnector::new();
    m3.set_active_keyset(advertised);
    m3.push_mint_quote_status_response(Err(crate::Error::UnknownQuote));
    push_mint_quote_status_from_response(&m3, &honest_quote);
    connectors.insert(
        member_id(3),
        Arc::new(m3) as Arc<dyn MintConnector + Send + Sync>,
    );

    let connector = FederatedMintConnector::new_with_config(
        bundle.public_config.clone(),
        connectors,
        FederatedMintConnectorConfig {
            quote_visibility_attempts: 1,
            ..FederatedMintConnectorConfig::default()
        },
    )
    .expect("federated mint connector");

    let created = connector
        .post_mint_quote(bolt11_quote_request(3))
        .await
        .expect("wallet must fall back to honest member when M1 returns invisible fake quote");
    assert_eq!(created.quote(), honest_quote.quote());
    assert_eq!(created.request(), honest_quote.request());
}
