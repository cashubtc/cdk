use cdk_common::database;
use tracing::instrument;

use super::nut21::ProtectedEndpoint;
use super::{
    Admission, AuthProof, AuthRequired, AuthToken, BlindAuthToken, BlindSignature, BlindedMessage,
    CurrencyUnit, Error, Mint, Proof,
};

impl Mint {
    /// Check if and what kind of auth is required for a method
    #[instrument(skip(self), fields(endpoint = ?method))]
    pub async fn is_protected(
        &self,
        method: &ProtectedEndpoint,
    ) -> Result<Option<AuthRequired>, Error> {
        if let Some(auth_db) = self.auth_localstore.as_ref() {
            if let Some(auth_required) = auth_db.get_auth_for_endpoint(method.clone()).await? {
                return Ok(Some(auth_required));
            }

            Ok(auth_db
                .get_auth_for_endpoints()
                .await?
                .into_iter()
                .filter_map(|(endpoint, auth)| endpoint.match_specificity(method).zip(auth))
                .max_by_key(|(specificity, _)| *specificity)
                .map(|(_, auth)| auth))
        } else {
            Ok(None)
        }
    }

    /// Verify Clear auth
    #[instrument(skip_all, fields(token_len = token.len()))]
    pub async fn verify_clear_auth(&self, token: String) -> Result<(), Error> {
        Ok(self
            .oidc_client
            .as_ref()
            .ok_or(Error::OidcNotSet)?
            .verify_cat(&token)
            .await?)
    }

    /// Verify Blind auth
    #[instrument(skip(self, token))]
    pub async fn verify_blind_auth(&self, token: &BlindAuthToken) -> Result<(), Error> {
        let keysets = self.keysets.load();
        let keyset = keysets
            .iter()
            .find(|k| k.id == token.auth_proof.keyset_id)
            .ok_or(Error::UnknownKeySet)?;

        if keyset.unit != CurrencyUnit::Auth {
            return Err(Error::BlindAuthFailed);
        }

        if keyset.is_expired() {
            return Err(Error::ExpiredKeyset);
        }

        let proof: Proof = token.auth_proof.clone().into();
        // NUT-00: a v3 proof carrying a DLEQ proof is malformed.
        proof.ensure_dleq_allowed()?;

        // A v3 BAT signs the request it authorizes (NUT-22); the server
        // attaches the request as it arrived.
        if token.auth_proof.keyset_id.get_version() == cdk_common::nut02::KeySetVersion::Version02 {
            let request = token.request.as_ref().ok_or(Error::BlindAuthFailed)?;
            token.auth_proof.verify_request(request).map_err(|err| {
                tracing::debug!("v3 blind auth witness rejected: {err}");
                Error::BlindAuthFailed
            })?;
        }

        self.signatory.verify_proofs(vec![proof]).await?;
        Ok(())
    }

    /// Verify Auth
    ///
    /// If it is a blind auth this will also burn the proof
    #[instrument(skip_all)]
    pub async fn verify_auth(
        &self,
        auth_token: Option<AuthToken>,
        endpoint: &ProtectedEndpoint,
    ) -> Result<(), Error> {
        let auth_required = if let Some(auth_required) = self.is_protected(endpoint).await? {
            tracing::trace!(
                "Auth required for endpoint: {:?}, type: {:?}",
                endpoint,
                auth_required
            );
            auth_required
        } else {
            tracing::trace!("No auth required for endpoint: {:?}", endpoint);
            return Ok(());
        };

        let auth_token = match auth_token {
            Some(token) => token,
            None => match auth_required {
                AuthRequired::Clear => {
                    tracing::warn!(
                        "No auth token provided for protected endpoint: {:?}, expected clear auth.",
                        endpoint
                    );
                    return Err(Error::ClearAuthRequired);
                }
                AuthRequired::Blind => {
                    tracing::warn!(
                        "No auth token provided for protected endpoint: {:?}, expected blind auth.",
                        endpoint
                    );
                    return Err(Error::BlindAuthRequired);
                }
            },
        };

        match (auth_required, auth_token) {
            (AuthRequired::Clear, AuthToken::ClearAuth(token)) => {
                tracing::debug!("Verifying clear auth token");
                match self.verify_clear_auth(token.clone()).await {
                    Ok(_) => tracing::info!("Clear auth verification successful"),
                    Err(e) => {
                        tracing::error!("Clear auth verification failed: {:?}", e);
                        return Err(e);
                    }
                }
            }
            (AuthRequired::Blind, AuthToken::BlindAuth(token)) => {
                tracing::debug!(
                    "Verifying blind auth token with keyset_id: {:?}",
                    token.auth_proof.keyset_id
                );

                match self.verify_blind_auth(&token).await {
                    Ok(_) => tracing::debug!("Blind auth signature verification successful"),
                    Err(e) => {
                        tracing::error!("Blind auth verification failed: {:?}", e);
                        return Err(e);
                    }
                }

                let auth_proof = token.auth_proof;
                let is_v3 = auth_proof.keyset_id.get_version()
                    == cdk_common::nut02::KeySetVersion::Version02;

                self.check_blind_auth_proof_spendable(auth_proof)
                    .await
                    .map_err(|err| {
                        tracing::error!("Failed to spend blind auth proof: {:?}", err);
                        if is_v3 && matches!(err, Error::TokenAlreadySpent) {
                            Error::BlindAuthFailed
                        } else {
                            err
                        }
                    })?;
            }
            (AuthRequired::Blind, AuthToken::ClearAuth(_)) => {
                tracing::warn!("Blind auth required but received clear auth");
                return Err(Error::BlindAuthRequired);
            }
            (AuthRequired::Clear, AuthToken::BlindAuth(_)) => {
                tracing::warn!("Clear auth required but received blind auth");
                return Err(Error::ClearAuthRequired);
            }
        }

        tracing::debug!("Auth verification completed successfully");
        Ok(())
    }

    /// Check state of blind auth proof and mark it as spent
    #[instrument(skip_all)]
    pub async fn check_blind_auth_proof_spendable(&self, proof: AuthProof) -> Result<(), Error> {
        tracing::trace!(
            "Checking if blind auth proof is spendable for keyset ID: {:?}",
            proof.keyset_id
        );

        // Get auth_localstore reference
        let auth_localstore = match self.auth_localstore.as_ref() {
            Some(store) => store,
            None => {
                tracing::error!("Auth localstore is not configured");
                return Err(Error::AmountKey);
            }
        };

        let mut tx = auth_localstore.begin_transaction().await?;

        match tx.add_proof(proof).await {
            Ok(()) => {}
            Err(database::Error::Duplicate) => {
                tracing::warn!("Blind auth token has already been spent");
                return Err(Error::TokenAlreadySpent);
            }
            Err(err) => {
                tracing::error!("Failed to spend blind auth proof: {:?}", err);
                return Err(err.into());
            }
        }

        tx.commit().await?;

        Ok(())
    }

    /// Blind Sign
    #[instrument(skip_all)]
    pub async fn auth_blind_sign(
        &self,
        blinded_message: &BlindedMessage,
    ) -> Result<BlindSignature, Error> {
        let keyset = self
            .get_keyset_info(&blinded_message.keyset_id)
            .ok_or(Error::UnknownKeySet)?;

        if keyset.unit != CurrencyUnit::Auth {
            return Err(Error::BlindAuthFailed);
        }

        // Blind auth tokens are signed before anything is stored, so an
        // overloaded signatory may refuse and the client retries.
        self.signatory
            .blind_sign(vec![blinded_message.to_owned()], Admission::Bounded)
            .await?
            .pop()
            .ok_or(Error::Internal)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;

    use bip39::Mnemonic;
    use cdk_common::amount::SplitTarget;
    use cdk_common::auth::oidc::{OidcClient, OidcHttpResponse, OidcHttpTransport};
    use cdk_common::nut00::KnownMethod;
    use cdk_common::nut22::MintAuthRequest;
    use cdk_common::nuts::{Id, PreMintSecrets};
    use cdk_common::secret::Secret;
    use cdk_common::{Amount, CurrencyUnit, HttpError, PaymentMethod, SecretKey, State};
    use cdk_fake_wallet::FakeWallet;

    use super::*;
    use crate::mint::{MintBuilder, MintMeltLimits};
    use crate::types::FeeReserve;

    async fn create_auth_enabled_mint() -> Arc<Mint> {
        let mint = build_auth_enabled_mint().await;
        mint.start().await.expect("start mint");
        mint
    }

    /// Builds an auth-enabled mint without starting it, so a test can still
    /// adjust it through `Arc::get_mut` before the background tasks share it.
    async fn build_auth_enabled_mint() -> Arc<Mint> {
        let db = Arc::new(cdk_sqlite::mint::memory::empty().await.expect("mint db"));
        let auth_db = Arc::new(
            cdk_sqlite::mint::MintSqliteAuthDatabase::new(":memory:")
                .await
                .expect("auth db"),
        );

        let mut mint_builder = MintBuilder::new(db.clone());

        let fee_reserve = FeeReserve {
            min_fee_reserve: 1.into(),
            percent_fee_reserve: 1.0,
        };
        let fake_payment_backend = FakeWallet::new(
            fee_reserve,
            HashMap::default(),
            HashSet::default(),
            2,
            CurrencyUnit::Sat,
        );

        mint_builder
            .add_payment_processor(
                CurrencyUnit::Sat,
                PaymentMethod::Known(KnownMethod::Bolt11),
                MintMeltLimits::new(1, 10_000),
                Arc::new(fake_payment_backend),
            )
            .await
            .expect("payment processor");

        let mnemonic = Mnemonic::generate(12).expect("mnemonic");
        mint_builder
            .with_pubkey(SecretKey::generate().public_key())
            .with_auth(
                auth_db,
                "https://example.com/.well-known/openid-configuration".to_string(),
                "test-client".to_string(),
                vec![],
            )
            .with_blind_auth(
                50,
                vec![ProtectedEndpoint::new(
                    super::super::nut21::Method::Post,
                    super::super::nut21::RoutePath::Swap,
                )],
            )
            .build_with_seed(db, &mnemonic.to_seed_normalized(""))
            .await
            .expect("mint")
    }

    fn output_for_keyset(keyset_id: Id) -> BlindedMessage {
        let fee_and_amounts = (0, vec![1]).into();

        PreMintSecrets::random(
            keyset_id,
            Amount::from(1),
            &SplitTarget::Value(1.into()),
            &fee_and_amounts,
        )
        .expect("premint secrets")
        .blinded_messages()
        .pop()
        .expect("blinded message")
    }

    /// A real v3 blind signature authorizes the exact request once. Failed
    /// request verification must leave the BAT available for its intended use.
    #[tokio::test]
    async fn v3_blind_auth_binds_request_and_rejects_replay() {
        use cdk_common::dhke::construct_proofs;
        use cdk_common::nuts::nut21::{Method, RoutePath};
        use cdk_common::nuts::nut22::AuthorizedRequest;
        use cdk_common::nuts::KeySetVersion;

        let mint = create_auth_enabled_mint().await;
        mint.rotate_keyset_by_version(
            CurrencyUnit::Auth,
            vec![1],
            0,
            KeySetVersion::Version02,
            None,
        )
        .await
        .unwrap();
        let keyset = mint.auth_pubkeys().unwrap().keysets.remove(0);
        let key = SecretKey::generate();
        let premint = PreMintSecrets::from_secrets(
            keyset.id,
            vec![Amount::from(1)],
            vec![Secret::from_point(&key.public_key())],
        )
        .unwrap();
        let promise = mint
            .auth_blind_sign(&premint.blinded_messages()[0])
            .await
            .unwrap();
        let proof = construct_proofs(vec![promise], premint.rs(), premint.secrets(), &keyset.keys)
            .unwrap()
            .remove(0);
        let mut token = BlindAuthToken::new(AuthProof {
            keyset_id: proof.keyset_id,
            secret: proof.secret,
            c: proof.c,
            dleq: None,
            witness: None,
        });
        let request = AuthorizedRequest::new("POST", "/v1/swap?b=2&a=1", b"{ \"inputs\": [] }");
        token.signing_key = Some(key);
        token.authorize(&request).unwrap();
        // Wire round-trip drops local context; the HTTP layer supplies it.
        let token: BlindAuthToken = token.to_string().parse().unwrap();
        let endpoint = ProtectedEndpoint::new(Method::Post, RoutePath::Swap);
        for changed in [
            AuthorizedRequest::new("GET", &request.target, b"{ \"inputs\": [] }"),
            AuthorizedRequest::new("POST", "/v1/swap?a=1&b=2", b"{ \"inputs\": [] }"),
            AuthorizedRequest::new("POST", &request.target, b"{\"inputs\":[]}"),
        ] {
            let mut invalid = token.clone();
            invalid.request = Some(changed);
            assert!(matches!(
                mint.verify_auth(Some(AuthToken::BlindAuth(Box::new(invalid))), &endpoint)
                    .await,
                Err(Error::BlindAuthFailed)
            ));
        }
        let mut valid = token;
        valid.request = Some(request);
        mint.verify_auth(
            Some(AuthToken::BlindAuth(Box::new(valid.clone()))),
            &endpoint,
        )
        .await
        .unwrap();
        assert!(matches!(
            mint.verify_auth(Some(AuthToken::BlindAuth(Box::new(valid))), &endpoint)
                .await,
            Err(Error::BlindAuthFailed)
        ));
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn auth_blind_sign_rejects_non_auth_keysets() {
        let mint = create_auth_enabled_mint().await;
        let active_keysets = mint.get_active_keysets();
        let auth_keyset_id = active_keysets
            .get(&CurrencyUnit::Auth)
            .copied()
            .expect("auth keyset");
        let sat_keyset_id = active_keysets
            .get(&CurrencyUnit::Sat)
            .copied()
            .expect("sat keyset");

        let auth_output = output_for_keyset(auth_keyset_id);
        mint.auth_blind_sign(&auth_output)
            .await
            .expect("auth keyset should sign");

        let sat_output = output_for_keyset(sat_keyset_id);
        let err = mint
            .auth_blind_sign(&sat_output)
            .await
            .expect_err("sat keyset must not sign through auth path");

        assert!(matches!(err, Error::BlindAuthFailed));
    }

    #[derive(Debug)]
    struct TestOidcTransport;

    #[async_trait::async_trait]
    impl OidcHttpTransport for TestOidcTransport {
        async fn get(&self, url: &str) -> Result<OidcHttpResponse, HttpError> {
            let body = if url.ends_with("/jwks") {
                serde_json::json!({
                    "keys": [{
                        "kty": "RSA",
                        "kid": "test",
                        "alg": "RS256",
                        "n": "pp9-ak3nTZZg4fI8xWgO45QWT4A9q0d3K0zMfPieOnIQhJT2Jtncb-kvYymmVAkfmv66bjvc2wK3SM1GvHQphEIpV5iFBvXNQ2NTPnwB6sxt4l8zuyqssc8NtvcFB7ty2o9URBp5m-ssgLtWd5vsi1j0daVkBte_pCJB6M-UI9T2bQbA86BHgiJPU_8Ki18qvlsxptoYQlr9GgbOyj0OD7_g2bD4hO0bV-SD-nl8psqjTNIfk5fqvsaudGQgFkqQuT0KhPHK1yRXWkWhoOsQPrEP6VB_uv4e_zRH9acwv9H-zn0OxaulkRJ2w74OObRruNCgqTQgxNQjdiISUKjY0w",
                        "e": "AQAB"
                    }]
                })
            } else {
                serde_json::json!({
                    "issuer": "https://example.com",
                    "jwks_uri": "https://example.com/jwks",
                    "token_endpoint": "https://example.com/token",
                    "device_authorization_endpoint": "https://example.com/device"
                })
            };
            Ok(OidcHttpResponse::new(200, serde_json::to_vec(&body)?))
        }

        async fn post_form(
            &self,
            _url: &str,
            _params: Vec<(String, String)>,
        ) -> Result<OidcHttpResponse, HttpError> {
            panic!("CAT verification does not POST")
        }
    }

    async fn mint_with_test_cat() -> (Arc<Mint>, AuthToken) {
        // Signed by a disposable test key, with an expiry in 2100.
        let cat = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3QifQ.eyJpc3MiOiJodHRwczovL2V4YW1wbGUuY29tIiwiY2xpZW50X2lkIjoidGVzdC1jbGllbnQiLCJleHAiOjQxMDI0NDQ4MDB9.cKzTzB8Y-tnvoYhRY5SrUGQtzTgw_Cvhc_MOB6c23cv6FWafEK5hUuDPHF89lvc8HOfPZ9L519-S2bR_ibF6PW4_ntG5olPhfQj_YiOmek-mtHg8aiXtRRH1G077WEH_FvW9wxwkoL-MpupZSoqN3RHftLdO9O3kxJm6sa9ylHuvepC2CNkHnqrIwHoI90xMzzV8lyf1d3ybnXtG-Vcso58vlh-DbNIfUyRNHJ-hz18q1OuSNuvRh8wb5thX3So971hs-eVNt2dfuuYd3Kk3eIGhmLwZbjmgATt3NltRp3h-iCyuP2zRsxhrlxP23MCiHSjTewHDnTCA1gBdbo5m0Q";
        let mut mint = build_auth_enabled_mint().await;
        Arc::get_mut(&mut mint)
            .expect("mint is not shared before start")
            .oidc_client = Some(OidcClient::with_transport(
            "https://example.com/.well-known/openid-configuration".to_string(),
            Some("test-client".to_string()),
            Arc::new(TestOidcTransport),
        ));
        (mint, AuthToken::ClearAuth(cat.to_string()))
    }

    #[tokio::test]
    async fn mint_blind_auth_validates_before_requesting_one_bounded_batch() {
        use crate::mint::tests::MockSignatory;

        let (mut mint, cat) = mint_with_test_cat().await;
        let mut signatory = MockSignatory::new(mint.signatory.keysets().await.unwrap());
        let (sender, mut requests) = tokio::sync::mpsc::unbounded_channel();
        signatory.signing_requests = Some(sender);
        Arc::get_mut(&mut mint).unwrap().signatory = Arc::new(signatory);

        let keysets = mint.get_active_keysets();
        let auth = keysets[&CurrencyUnit::Auth];
        let outputs = vec![output_for_keyset(auth), output_for_keyset(auth)];
        let issue = |outputs| mint.mint_blind_auth(cat.clone(), MintAuthRequest { outputs });
        assert!(issue(Vec::new()).await.unwrap().signatures.is_empty());

        let mut invalid_amount = outputs.clone();
        invalid_amount[1].amount = Amount::from(2);
        assert!(matches!(issue(invalid_amount).await, Err(Error::AmountKey)));
        let sat = output_for_keyset(keysets[&CurrencyUnit::Sat]);
        assert!(matches!(
            issue(vec![sat]).await,
            Err(Error::BlindAuthFailed)
        ));
        assert!(requests.is_empty());

        assert!(matches!(issue(outputs.clone()).await, Err(Error::Busy)));
        assert_eq!(requests.try_recv().unwrap(), (outputs, Admission::Bounded));
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn mint_blind_auth_rejects_inactive_keysets() {
        let (mint, cat) = mint_with_test_cat().await;
        mint.start().await.expect("start mint");
        let keyset_id = mint.get_active_keysets()[&CurrencyUnit::Auth];
        let output = output_for_keyset(keyset_id);

        mint.mint_blind_auth(
            cat.clone(),
            MintAuthRequest {
                outputs: vec![output.clone()],
            },
        )
        .await
        .expect("active auth outputs must be accepted");

        mint.rotate_keyset(CurrencyUnit::Auth, vec![1], 0, true, None)
            .await
            .expect("rotate auth keyset");
        assert!(!mint.get_keyset_info(&keyset_id).unwrap().active);
        mint.auth_blind_sign(&output)
            .await
            .expect("signing an already accepted auth output must survive rotation");

        let err = mint
            .mint_blind_auth(
                cat,
                MintAuthRequest {
                    outputs: vec![output],
                },
            )
            .await
            .expect_err("new auth requests must reject inactive outputs");
        assert!(matches!(err, Error::InactiveKeyset));
        mint.stop().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_blind_auth_proof_spend_rejects_replay() {
        let mint = create_auth_enabled_mint().await;
        let keyset_id = mint
            .get_active_keysets()
            .get(&CurrencyUnit::Auth)
            .copied()
            .expect("auth keyset");
        let proof = AuthProof {
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            dleq: None,
            witness: None,
        };
        let y = proof.y().expect("proof y");

        let (first, second) = tokio::join!(
            mint.check_blind_auth_proof_spendable(proof.clone()),
            mint.check_blind_auth_proof_spendable(proof)
        );

        assert!(matches!(
            (&first, &second),
            (Ok(()), Err(Error::TokenAlreadySpent)) | (Err(Error::TokenAlreadySpent), Ok(()))
        ));
        let states = mint
            .auth_localstore
            .as_ref()
            .expect("auth database")
            .get_proofs_states(&[y])
            .await
            .expect("proof state");
        assert_eq!(states, vec![Some(State::Spent)]);
    }

    #[tokio::test]
    async fn verify_blind_auth_rejects_v3_token_with_dleq() {
        use cdk_common::dhke::{blind_secret, construct_proofs};
        use cdk_common::nuts::nut02::KeySetVersion;
        use cdk_common::nuts::nut22::AuthorizedRequest;
        use cdk_common::nuts::{nut12, BlindingFactor, ProofDleq};

        let mint = create_auth_enabled_mint().await;
        mint.rotate_keyset_by_version(
            CurrencyUnit::Auth,
            vec![1],
            0,
            KeySetVersion::Version02,
            None,
        )
        .await
        .expect("rotate auth keyset to v3");
        let keyset = mint
            .auth_pubkeys()
            .expect("auth pubkeys")
            .keysets
            .pop()
            .expect("auth keyset");
        assert_eq!(keyset.id.get_version(), KeySetVersion::Version02);

        let (secret, key) = Secret::generate_for_version(KeySetVersion::Version02);
        let (blinded_secret, r) =
            blind_secret(&secret, None, KeySetVersion::Version02).expect("blind secret");
        let output = BlindedMessage::new(Amount::from(1), keyset.id, blinded_secret);
        let signature = mint
            .auth_blind_sign(&output)
            .await
            .expect("blind signature");
        let proof = construct_proofs(vec![signature], vec![r], vec![secret], &keyset.keys)
            .expect("proof")
            .pop()
            .expect("one proof");
        // A v3 BAT signs the request it authorizes.
        let request = AuthorizedRequest::new("POST", "/v1/swap", b"{}");
        let mut token = BlindAuthToken::new(AuthProof::try_from(proof).expect("auth proof"));
        token.signing_key = key;
        token.authorize(&request).expect("sign request");
        token.request = Some(request);

        let mut with_dleq = token.clone();
        with_dleq.auth_proof.dleq = Some(ProofDleq::new(
            SecretKey::generate(),
            SecretKey::generate(),
            BlindingFactor::generate(),
        ));
        let result = mint.verify_blind_auth(&with_dleq).await;
        assert!(
            matches!(result, Err(Error::NUT12(nut12::Error::UnexpectedDleqProof))),
            "expected UnexpectedDleqProof, got: {result:?}"
        );

        mint.verify_blind_auth(&token)
            .await
            .expect("the same token without a DLEQ verifies");
    }

    #[tokio::test]
    async fn auth_pubkeys_returns_active_keyset_after_rotations() {
        let mint = create_auth_enabled_mint().await;

        for rotation in 1..=10 {
            mint.rotate_keyset(CurrencyUnit::Auth, vec![1], 0, true, None)
                .await
                .expect("rotate auth keyset");

            let active_auth_id = mint
                .get_active_keysets()
                .get(&CurrencyUnit::Auth)
                .copied()
                .expect("active auth keyset");

            let response = mint.auth_pubkeys().expect("auth pubkeys");
            let returned = response
                .keysets
                .first()
                .expect("auth pubkeys should include one keyset");

            assert_eq!(
                returned.id, active_auth_id,
                "rotation {rotation}: auth_pubkeys must return the active auth keyset id"
            );
            assert_eq!(
                returned.active,
                Some(true),
                "rotation {rotation}: auth_pubkeys must return an active keyset"
            );
        }
    }
}
