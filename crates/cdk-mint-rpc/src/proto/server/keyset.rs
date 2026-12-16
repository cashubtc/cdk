//! Keyset administration service.

use std::str::FromStr;

use cdk::mint::MintKeySetInfo;
use cdk::nuts::{CurrencyUnit, KeySetVersion};
use tonic::{Request, Response, Status};

use super::MintRPCServer;
use crate::keyset::keyset_service_server::KeysetService;
use crate::keyset::KeysetVersion;

impl MintRPCServer {
    /// Rotates to the next keyset for the given unit
    async fn rotate_keyset(
        &self,
        unit: CurrencyUnit,
        amounts: Vec<u64>,
        input_fee_ppk: Option<u64>,
        keyset_version: KeySetVersion,
        final_expiry: Option<u64>,
    ) -> Result<MintKeySetInfo, Status> {
        self.ensure_mutation_allowed().await?;
        self.mint
            .rotate_keyset_by_version(
                unit,
                amounts,
                input_fee_ppk.unwrap_or(0),
                keyset_version,
                final_expiry,
            )
            .await
            .map_err(|_| Status::invalid_argument("Could not rotate keyset".to_string()))
    }
}

#[tonic::async_trait]
impl KeysetService for MintRPCServer {
    /// Rotates to the next keyset for the specified currency unit
    async fn rotate_next_keyset(
        &self,
        request: Request<crate::keyset::RotateNextKeysetRequest>,
    ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
        let request = request.into_inner();

        let requested = request
            .keyset_version
            .map(|raw| match KeysetVersion::try_from(raw) {
                Ok(KeysetVersion::V1) => Ok(KeySetVersion::Version00),
                Ok(KeysetVersion::V2) => Ok(KeySetVersion::Version01),
                Ok(KeysetVersion::V3) => Ok(KeySetVersion::Version02),
                Ok(KeysetVersion::Unspecified) | Err(_) => Err(Status::invalid_argument(format!(
                    "Invalid keyset version: {raw}"
                ))),
            })
            .transpose()?;
        if let (Some(version), Some(use_v2)) = (requested, request.use_keyset_v2) {
            let legacy_version = match use_v2 {
                true => KeySetVersion::Version01,
                false => KeySetVersion::Version00,
            };
            if version != legacy_version {
                return Err(Status::invalid_argument(
                    "keyset_version and use_keyset_v2 must select the same version",
                ));
            }
        }
        let keyset_version = requested.unwrap_or(match request.use_keyset_v2 {
            Some(false) => KeySetVersion::Version00,
            // V3 (BLS) is opt-in; an unspecified version keeps creating V2.
            Some(true) | None => KeySetVersion::Version01,
        });

        keyset_version
            .validate_unit_str(&request.unit)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let unit = CurrencyUnit::from_str(&request.unit)
            .map_err(|_| Status::invalid_argument("Invalid unit".to_string()))?;

        let keyset = self
            .rotate_keyset(
                unit,
                request.amounts,
                request.input_fee_ppk,
                keyset_version,
                request.final_expiry,
            )
            .await?;
        Ok(Response::new(keyset_response(keyset)))
    }

    async fn stage_delegated_keyset(
        &self,
        request: Request<crate::keyset::RotateNextKeysetRequest>,
    ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
        self.ensure_mutation_allowed().await?;
        let request = request.into_inner();
        if request.keyset_version != Some(KeysetVersion::V3 as i32)
            || request.use_keyset_v2.is_some()
        {
            return Err(Status::invalid_argument("Delegation staging requires v3"));
        }
        KeySetVersion::Version02
            .validate_unit_str(&request.unit)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let unit = CurrencyUnit::from_str(&request.unit)
            .map_err(|_| Status::invalid_argument("Invalid unit"))?;
        let keyset = self
            .mint
            .stage_delegated_keyset(
                unit,
                request.amounts,
                request.input_fee_ppk.unwrap_or(0),
                request.final_expiry,
            )
            .await
            .map_err(|error| Status::failed_precondition(error.to_string()))?;
        Ok(Response::new(keyset_response(keyset)))
    }

    async fn activate_delegated_keyset(
        &self,
        request: Request<crate::keyset::ActivateDelegatedKeysetRequest>,
    ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
        self.ensure_mutation_allowed().await?;
        let id = request
            .into_inner()
            .id
            .parse()
            .map_err(|_| Status::invalid_argument("Invalid keyset ID"))?;
        let keyset = self
            .mint
            .activate_delegated_keyset(id)
            .await
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        Ok(Response::new(keyset_response(keyset)))
    }

    /// Rotates to the next keyset requiring an explicit `keyset_version`.
    async fn rotate_next_keyset_with_version(
        &self,
        request: Request<crate::keyset::RotateNextKeysetRequest>,
    ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
        if request.get_ref().keyset_version.is_none() {
            return Err(Status::invalid_argument("keyset_version is required"));
        }

        self.rotate_next_keyset(request).await
    }

    /// Retrieves the cumulative issued and redeemed ecash totals of each keyset
    async fn get_keyset_totals(
        &self,
        _request: Request<crate::keyset::GetKeysetTotalsRequest>,
    ) -> Result<Response<crate::keyset::GetKeysetTotalsResponse>, Status> {
        let total_issued = self
            .mint
            .total_issued()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;
        let total_redeemed = self
            .mint
            .total_redeemed()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        let mut keyset_totals: Vec<_> = self
            .mint
            .keysets()
            .keysets
            .into_iter()
            .map(|keyset| crate::keyset::KeysetTotal {
                keyset_id: keyset.id.to_string(),
                unit: keyset.unit.to_string(),
                total_issued: total_issued
                    .get(&keyset.id)
                    .map_or(0, |amount| amount.to_u64()),
                total_redeemed: total_redeemed
                    .get(&keyset.id)
                    .map_or(0, |amount| amount.to_u64()),
            })
            .collect();
        keyset_totals.sort_by(|a, b| {
            a.unit
                .cmp(&b.unit)
                .then_with(|| a.keyset_id.cmp(&b.keyset_id))
        });

        Ok(Response::new(crate::keyset::GetKeysetTotalsResponse {
            keyset_totals,
        }))
    }
}

fn keyset_response(keyset: MintKeySetInfo) -> crate::keyset::RotateNextKeysetResponse {
    crate::keyset::RotateNextKeysetResponse {
        id: keyset.id.to_string(),
        unit: keyset.unit.to_string(),
        amounts: keyset.amounts,
        input_fee_ppk: keyset.input_fee_ppk,
    }
}

#[cfg(test)]
mod tests {
    use cdk::nuts::{BlindSignature, Id, Proof, SecretKey, State};
    use cdk::secret::Secret;
    use cdk::Amount;
    use cdk_common::mint::Operation;

    use super::super::test_utils::create_test_rpc_server;
    use super::*;

    #[tokio::test]
    async fn test_keyset_service_rotate_next_keyset() {
        let server = create_test_rpc_server().await;

        let response = KeysetService::rotate_next_keyset(
            &server,
            Request::new(crate::keyset::RotateNextKeysetRequest {
                unit: "sat".to_string(),
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: Some(1),
                use_keyset_v2: Some(true),
                keyset_version: None,
                final_expiry: None,
            }),
        )
        .await
        .unwrap();

        let response = response.into_inner();
        assert!(!response.id.is_empty());
        assert_eq!(response.unit, "sat");
        assert_eq!(response.amounts, vec![1, 2, 4, 8]);
        assert_eq!(response.input_fee_ppk, 1);
    }
    #[tokio::test]
    async fn test_keyset_version_selection_and_legacy_defaults() {
        let server = create_test_rpc_server().await;
        for (explicit, legacy, expected) in [
            (None, None, KeySetVersion::Version01),
            (None, Some(false), KeySetVersion::Version00),
            (None, Some(true), KeySetVersion::Version01),
            (Some(KeysetVersion::V1), None, KeySetVersion::Version00),
            (Some(KeysetVersion::V2), None, KeySetVersion::Version01),
            (Some(KeysetVersion::V3), None, KeySetVersion::Version02),
            (
                Some(KeysetVersion::V1),
                Some(false),
                KeySetVersion::Version00,
            ),
            (
                Some(KeysetVersion::V2),
                Some(true),
                KeySetVersion::Version01,
            ),
        ] {
            let response = KeysetService::rotate_next_keyset(
                &server,
                Request::new(crate::keyset::RotateNextKeysetRequest {
                    unit: "sat".to_owned(),
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: Some(1),
                    use_keyset_v2: legacy,
                    keyset_version: explicit.map(i32::from),
                    final_expiry: None,
                }),
            )
            .await
            .unwrap()
            .into_inner();
            let id = cdk::nuts::Id::from_str(&response.id).unwrap();
            assert_eq!(id.get_version(), expected);
            assert!(server.mint.keyset(&id).is_some());
        }
    }

    #[tokio::test]
    async fn test_conflicting_keyset_versions_do_not_rotate() {
        let server = create_test_rpc_server().await;
        let before = server.mint.pubkeys();
        for (version, legacy) in [
            (KeysetVersion::V1, true),
            (KeysetVersion::V2, false),
            (KeysetVersion::V3, true),
            (KeysetVersion::V3, false),
        ] {
            let error = KeysetService::rotate_next_keyset(
                &server,
                Request::new(crate::keyset::RotateNextKeysetRequest {
                    unit: "sat".to_owned(),
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: Some(0),
                    use_keyset_v2: Some(legacy),
                    keyset_version: Some(version.into()),
                    final_expiry: None,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
            assert_eq!(
                error.message(),
                "keyset_version and use_keyset_v2 must select the same version"
            );
            assert_eq!(server.mint.pubkeys(), before);
        }
    }

    #[tokio::test]
    async fn v3_rotation_checks_the_original_unit() {
        let server = create_test_rpc_server().await;
        let before = server.mint.pubkeys();
        let error = KeysetService::rotate_next_keyset(
            &server,
            Request::new(crate::keyset::RotateNextKeysetRequest {
                unit: "SAT".to_string(),
                amounts: vec![1, 2, 4],
                keyset_version: Some(KeysetVersion::V3 as i32),
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert_eq!(server.mint.pubkeys(), before);
    }

    #[tokio::test]
    async fn test_invalid_keyset_version_does_not_rotate() {
        let server = create_test_rpc_server().await;
        let before = server.mint.pubkeys();
        for version in [KeysetVersion::Unspecified as i32, -1, 4, i32::MAX] {
            let error = KeysetService::rotate_next_keyset(
                &server,
                Request::new(crate::keyset::RotateNextKeysetRequest {
                    unit: "sat".to_owned(),
                    amounts: vec![1, 2, 4, 8],
                    input_fee_ppk: Some(0),
                    use_keyset_v2: Some(true),
                    keyset_version: Some(version),
                    final_expiry: None,
                }),
            )
            .await
            .unwrap_err();
            assert_eq!(error.code(), tonic::Code::InvalidArgument);
        }
        assert_eq!(server.mint.pubkeys(), before);
    }

    #[tokio::test]
    async fn test_legacy_mint_rotation_api_preserves_versions() {
        let server = create_test_rpc_server().await;
        for (legacy, expected) in [
            (false, KeySetVersion::Version00),
            (true, KeySetVersion::Version01),
        ] {
            let keyset = server
                .mint
                .rotate_keyset(CurrencyUnit::Sat, vec![1, 2, 4], 0, legacy, None)
                .await
                .unwrap();
            assert_eq!(keyset.id.get_version(), expected);
            assert!(server.mint.keyset(&keyset.id).is_some());
        }
    }

    /// Records issued signatures and spent proofs on a keyset
    async fn record_totals(server: &MintRPCServer, keyset_id: Id, issued: u64, redeemed: u64) {
        let signature = BlindSignature {
            amount: Amount::from(issued),
            keyset_id,
            c: SecretKey::generate().public_key().into(),
            dleq: None,
        };
        let proof = Proof {
            amount: Amount::from(redeemed),
            keyset_id,
            secret: Secret::generate(),
            c: SecretKey::generate().public_key().into(),
            witness: None,
            dleq: None,
            p2pk_e: None,
            spend_info: None,
        };
        let operation =
            Operation::new_swap(Amount::from(issued), Amount::from(redeemed), Amount::ZERO);

        let mut tx = server.mint.localstore().begin_transaction().await.unwrap();
        tx.add_blind_signatures(
            &[SecretKey::generate().public_key().into()],
            &[signature],
            None,
        )
        .await
        .unwrap();
        let proof_ys = [proof.y().unwrap()];
        let mut proofs = tx
            .add_proofs(vec![proof], &proof_ys, None, &operation)
            .await
            .unwrap();
        tx.update_proofs_state(&mut proofs, State::Spent)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    async fn get_keyset_totals(server: &MintRPCServer) -> Vec<crate::keyset::KeysetTotal> {
        KeysetService::get_keyset_totals(
            server,
            Request::new(crate::keyset::GetKeysetTotalsRequest {}),
        )
        .await
        .unwrap()
        .into_inner()
        .keyset_totals
    }

    #[tokio::test]
    async fn test_keyset_service_get_keyset_totals_reports_each_keyset() {
        let server = create_test_rpc_server().await;
        let inactive_sat = server.mint.keysets().keysets[0].id;
        let active_sat = server
            .mint
            .rotate_keyset(CurrencyUnit::Sat, vec![1, 2, 4, 8], 0, true, None)
            .await
            .unwrap()
            .id;
        let usd = server
            .mint
            .rotate_keyset(CurrencyUnit::Usd, vec![1, 2, 4, 8], 0, true, None)
            .await
            .unwrap()
            .id;

        record_totals(&server, inactive_sat, 300, 100).await;
        record_totals(&server, active_sat, 40, 15).await;
        record_totals(&server, usd, 50, 20).await;

        // Unit first, so sorting gives the documented order: unit, then keyset ID.
        let mut expected = vec![
            ("sat".to_owned(), inactive_sat.to_string(), 300, 100),
            ("sat".to_owned(), active_sat.to_string(), 40, 15),
            ("usd".to_owned(), usd.to_string(), 50, 20),
        ];
        expected.sort();
        let actual: Vec<_> = get_keyset_totals(&server)
            .await
            .into_iter()
            .map(|k| (k.unit, k.keyset_id, k.total_issued, k.total_redeemed))
            .collect();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn test_keyset_service_get_keyset_totals_reports_zeros_without_activity() {
        let server = create_test_rpc_server().await;

        let keyset_totals = get_keyset_totals(&server).await;

        assert_eq!(keyset_totals.len(), 1);
        assert_eq!(keyset_totals[0].total_issued, 0);
        assert_eq!(keyset_totals[0].total_redeemed, 0);
    }

    #[tokio::test]
    async fn test_keyset_service_get_keyset_totals_leaves_out_auth_keysets() {
        let server = create_test_rpc_server().await;
        let auth = server
            .mint
            .rotate_keyset(CurrencyUnit::Auth, vec![1], 0, true, None)
            .await
            .unwrap()
            .id;
        record_totals(&server, auth, 5, 2).await;

        let keyset_totals = get_keyset_totals(&server).await;

        let auth = auth.to_string();
        assert!(!keyset_totals.is_empty());
        assert!(keyset_totals.iter().all(|k| k.keyset_id != auth));
    }

    #[tokio::test]
    async fn test_rotate_next_keyset_with_version_requires_keyset_version() {
        let server = create_test_rpc_server().await;
        let before = server.mint.pubkeys();

        let err = KeysetService::rotate_next_keyset_with_version(
            &server,
            Request::new(crate::keyset::RotateNextKeysetRequest {
                unit: "sat".to_owned(),
                amounts: vec![1, 2, 4, 8],
                input_fee_ppk: None,
                use_keyset_v2: Some(true),
                keyset_version: None,
                final_expiry: None,
            }),
        )
        .await
        .unwrap_err();

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert_eq!(server.mint.pubkeys(), before);
    }

    #[tokio::test]
    async fn test_cli_v3_rotation_fails_without_rotating_legacy_server() {
        use clap::Parser;
        use tokio::net::TcpListener;
        use tonic::transport::{Endpoint, Server};

        use crate::keyset::keyset_service_client::KeysetServiceClient;
        use crate::keyset::keyset_service_server::KeysetServiceServer;
        use crate::mint_rpc_cli::subcommands::{rotate_next_keyset, RotateNextKeysetCommand};

        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            rotation: RotateNextKeysetCommand,
        }

        /// Simulates a pre-v3 server (e.g. v0.18.7) that ignores unknown field
        /// `keyset_version`, defaults missing `use_keyset_v2` to v2, and does
        /// not implement `RotateNextKeysetWithVersion`.
        struct LegacyServer(MintRPCServer);

        #[tonic::async_trait]
        impl KeysetService for LegacyServer {
            async fn rotate_next_keyset(
                &self,
                request: Request<crate::keyset::RotateNextKeysetRequest>,
            ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
                let mut req = request.into_inner();
                req.keyset_version = None;
                KeysetService::rotate_next_keyset(&self.0, Request::new(req)).await
            }

            async fn rotate_next_keyset_with_version(
                &self,
                _request: Request<crate::keyset::RotateNextKeysetRequest>,
            ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
                Err(Status::unimplemented("Method not found"))
            }

            async fn stage_delegated_keyset(
                &self,
                _request: Request<crate::keyset::RotateNextKeysetRequest>,
            ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
                Err(Status::unimplemented("Method not found"))
            }

            async fn activate_delegated_keyset(
                &self,
                _request: Request<crate::keyset::ActivateDelegatedKeysetRequest>,
            ) -> Result<Response<crate::keyset::RotateNextKeysetResponse>, Status> {
                Err(Status::unimplemented("Method not found"))
            }

            async fn get_keyset_totals(
                &self,
                request: Request<crate::keyset::GetKeysetTotalsRequest>,
            ) -> Result<Response<crate::keyset::GetKeysetTotalsResponse>, Status> {
                KeysetService::get_keyset_totals(&self.0, request).await
            }
        }

        // Mixed-version: v3 CLI against a legacy server must fail and leave active keysets intact.
        let legacy_rpc = create_test_rpc_server().await;
        let legacy_before = legacy_rpc.mint.pubkeys();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tonic::transport::server::TcpIncoming::from(listener);
        let legacy_handle = tokio::spawn(
            Server::builder()
                .add_service(KeysetServiceServer::new(LegacyServer(legacy_rpc.clone())))
                .serve_with_incoming(incoming),
        );

        let channel = Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = KeysetServiceClient::new(channel);
        let cmd = Cli::parse_from(["test", "--keyset-version", "v3"]).rotation;
        let err = rotate_next_keyset(&mut client, &cmd).await.unwrap_err();
        assert!(
            err.to_string().contains("v3"),
            "unexpected error message: {err}"
        );
        assert_eq!(legacy_rpc.mint.pubkeys(), legacy_before);
        legacy_handle.abort();

        // Current server: v3 CLI succeeds and activates a v3 keyset.
        let current_rpc = create_test_rpc_server().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = tonic::transport::server::TcpIncoming::from(listener);
        let current_handle = tokio::spawn(
            Server::builder()
                .add_service(KeysetServiceServer::new(current_rpc.clone()))
                .serve_with_incoming(incoming),
        );

        let channel = Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = KeysetServiceClient::new(channel);
        rotate_next_keyset(&mut client, &cmd).await.unwrap();
        assert!(current_rpc
            .mint
            .pubkeys()
            .keysets
            .iter()
            .any(|ks| ks.unit == CurrencyUnit::Sat
                && ks.id.get_version() == KeySetVersion::Version02));
        current_handle.abort();
    }
}
