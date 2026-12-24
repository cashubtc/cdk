//! This module contains the generated gRPC server code for the Signatory service.
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use cdk_common::grpc::create_version_check_interceptor;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_stream::wrappers::WatchStream;
use tokio_stream::{Stream, StreamExt};
use tonic::metadata::MetadataMap;
use tonic::transport::server::{Connected, TcpIncoming};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};

use crate::proto::{self, signatory_server};
use crate::signatory::Signatory;

/// The server implementation for the Signatory service.
pub struct CdkSignatoryServer<S, T>
where
    S: Signatory + Send + Sync + 'static,
    T: SignatoryLoader<S> + 'static,
{
    loader: T,
    _phantom: std::marker::PhantomData<S>,
}

impl<S, T> CdkSignatoryServer<S, T>
where
    S: Signatory + Send + Sync + 'static,
    T: SignatoryLoader<S> + 'static,
{
    pub fn new(loader: T) -> Self {
        Self {
            loader,
            _phantom: std::marker::PhantomData,
        }
    }

    async fn load_signatory(&self, metadata: &MetadataMap) -> Result<Arc<S>, Status> {
        self.loader
            .load_signatory(metadata)
            .await
            .map_err(|_| Status::internal("Failed to load signatory"))
    }
}

/// The status a signatory at capacity answers with.
///
/// Sent as a gRPC status rather than an in-band error code, so clients that
/// predate [`cdk_common::Error::Busy`] still read it as a generic failure.
fn busy_status() -> Status {
    Status::resource_exhausted(cdk_common::Error::Busy.to_string())
}

#[tonic::async_trait]
impl<S, T> signatory_server::Signatory for CdkSignatoryServer<S, T>
where
    S: Signatory + Send + Sync + 'static,
    T: SignatoryLoader<S> + 'static,
{
    #[tracing::instrument(skip_all)]
    async fn blind_sign(
        &self,
        request: Request<proto::BlindedMessages>,
    ) -> Result<Response<proto::BlindSignResponse>, Status> {
        let metadata = request.metadata();
        let signatory = self.load_signatory(metadata).await?;

        let request = request.into_inner();
        // An unknown value reads as the default, `Unbounded`: never refusing
        // is the behaviour every client already copes with.
        let admission = request.admission().into();
        let mut converted_messages = Vec::with_capacity(request.blinded_messages.len());
        for msg in request.blinded_messages {
            converted_messages.push(msg.try_into()?);
        }

        let result = match signatory.blind_sign(converted_messages, admission).await {
            Ok(blind_signatures) => proto::BlindSignResponse {
                sigs: Some(proto::BlindSignatures {
                    blind_signatures: blind_signatures
                        .into_iter()
                        .map(|blind_sign| blind_sign.into())
                        .collect(),
                }),
                ..Default::default()
            },
            Err(cdk_common::Error::Busy) => return Err(busy_status()),
            Err(err) => proto::BlindSignResponse {
                error: Some(err.into()),
                ..Default::default()
            },
        };

        Ok(Response::new(result))
    }

    #[tracing::instrument(skip_all)]
    async fn verify_proofs(
        &self,
        request: Request<proto::Proofs>,
    ) -> Result<Response<proto::BooleanResponse>, Status> {
        let metadata = request.metadata();
        let signatory = self.load_signatory(metadata).await?;

        let proofs = request.into_inner().proof;

        let mut converted_proofs = Vec::with_capacity(proofs.len());
        for p in proofs {
            converted_proofs.push(p.try_into()?);
        }

        let result = match signatory.verify_proofs(converted_proofs).await {
            Ok(()) => proto::BooleanResponse {
                success: true,
                ..Default::default()
            },

            Err(cdk_common::Error::Busy) => return Err(busy_status()),
            Err(cdk_common::Error::DHKE(_)) => proto::BooleanResponse {
                success: false,
                ..Default::default()
            },
            Err(err) => proto::BooleanResponse {
                error: Some(err.into()),
                ..Default::default()
            },
        };

        Ok(Response::new(result))
    }

    async fn keysets(
        &self,
        request: Request<proto::EmptyRequest>,
    ) -> Result<Response<proto::KeysResponse>, Status> {
        let metadata = request.metadata();
        let signatory = self.load_signatory(metadata).await?;
        let result = match signatory.keysets().await {
            Ok(result) => proto::KeysResponse {
                keysets: Some(result.into()),
                ..Default::default()
            },
            Err(err) => proto::KeysResponse {
                error: Some(err.into()),
                ..Default::default()
            },
        };

        Ok(Response::new(result))
    }

    type SubscribeKeysetsStream =
        Pin<Box<dyn Stream<Item = Result<proto::KeysResponse, Status>> + Send>>;

    async fn subscribe_keysets(
        &self,
        request: Request<proto::EmptyRequest>,
    ) -> Result<Response<Self::SubscribeKeysetsStream>, Status> {
        let metadata = request.metadata();
        let signatory = self.load_signatory(metadata).await?;
        let receiver = signatory
            .subscribe_keysets()
            .await
            .map_err(|err| Status::internal(err.to_string()))?;

        // WatchStream yields the current value on subscribe, then each replaced
        // value, giving "snapshot first, then one per rotation".
        let stream = WatchStream::new(receiver).map(|keysets| {
            Ok(proto::KeysResponse {
                keysets: Some(keysets.into()),
                ..Default::default()
            })
        });

        Ok(Response::new(Box::pin(stream)))
    }

    async fn rotate_keyset(
        &self,
        request: Request<proto::RotationRequest>,
    ) -> Result<Response<proto::KeyRotationResponse>, Status> {
        let metadata = request.metadata();
        let signatory = self.load_signatory(metadata).await?;
        let mint_keyset_info = match signatory
            .rotate_keyset(request.into_inner().try_into()?)
            .await
        {
            Ok(result) => proto::KeyRotationResponse {
                keyset: Some(result.into()),
                ..Default::default()
            },
            Err(err) => proto::KeyRotationResponse {
                error: Some(err.into()),
                ..Default::default()
            },
        };

        Ok(Response::new(mint_keyset_info))
    }

    #[tracing::instrument(skip_all)]
    async fn reconstruct_dleq(
        &self,
        request: Request<proto::ReconstructDleqRequest>,
    ) -> Result<Response<proto::ReconstructDleqResponse>, Status> {
        let metadata = request.metadata();
        let signatory = self.load_signatory(metadata).await?;

        let entries = request.into_inner().entries;
        let mut converted_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            converted_entries.push(entry.try_into()?);
        }

        let result = match signatory.reconstruct_dleq(converted_entries).await {
            Ok(blind_signatures) => proto::ReconstructDleqResponse {
                sigs: Some(proto::BlindSignatures {
                    blind_signatures: blind_signatures
                        .into_iter()
                        .map(|blind_sign| blind_sign.into())
                        .collect(),
                }),
                ..Default::default()
            },
            Err(cdk_common::Error::Busy) => return Err(busy_status()),
            Err(err) => proto::ReconstructDleqResponse {
                error: Some(err.into()),
                ..Default::default()
            },
        };

        Ok(Response::new(result))
    }
}

/// Trait for loading a signatory instance from gRPC metadata
#[async_trait::async_trait]
pub trait SignatoryLoader<S>: Send + Sync {
    /// Loads the signatory instance based on the provided metadata.
    async fn load_signatory(&self, metadata: &MetadataMap) -> Result<Arc<S>, ()>;
}

#[async_trait::async_trait]
impl<T> SignatoryLoader<T> for Arc<T>
where
    T: Signatory + Send + Sync + 'static,
{
    async fn load_signatory(&self, _metadata: &MetadataMap) -> Result<Arc<T>, ()> {
        Ok(self.clone())
    }
}

/// Error type for the gRPC server
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Transport error
    #[error(transparent)]
    Transport(#[from] tonic::transport::Error),
    /// Io error
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// A gRPC signatory server whose TLS configuration has been validated and
/// whose TCP listener is already bound.
#[derive(Debug)]
pub struct BoundGrpcServer {
    server: Server,
    listener: tokio::net::TcpListener,
}

impl BoundGrpcServer {
    /// Serve the signatory RPC service on the already-bound listener.
    pub async fn serve<S, T>(self, signatory_loader: T) -> Result<(), Error>
    where
        S: Signatory + Send + Sync + 'static,
        T: SignatoryLoader<S> + 'static,
    {
        let incoming = TcpIncoming::from(self.listener).with_nodelay(Some(true));
        serve_with_server(self.server, signatory_loader, incoming).await
    }
}

/// Validate TLS configuration and bind the gRPC listener before starting
/// background tasks such as automatic keyset rotation.
pub async fn bind_grpc_server<I: AsRef<Path>>(
    addr: SocketAddr,
    tls_dir: Option<I>,
) -> Result<BoundGrpcServer, Error> {
    tracing::info!("Starting RPC server {}", addr);

    #[cfg(not(target_arch = "wasm32"))]
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    let server = match tls_dir {
        Some(tls_dir) => {
            tracing::info!("TLS configuration found, starting secure server");
            let tls_dir = tls_dir.as_ref();
            let server_pem_path = tls_dir.join("server.pem");
            let server_key_path = tls_dir.join("server.key");
            let ca_pem_path = tls_dir.join("ca.pem");

            if !server_pem_path.exists() {
                tracing::error!(
                    "Server certificate file does not exist: {}",
                    server_pem_path.display()
                );
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "Server certificate file not found: {}",
                        server_pem_path.display()
                    ),
                )));
            }

            if !server_key_path.exists() {
                tracing::error!(
                    "Server key file does not exist: {}",
                    server_key_path.display()
                );
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Server key file not found: {}", server_key_path.display()),
                )));
            }

            if !ca_pem_path.exists() {
                tracing::error!(
                    "CA certificate file does not exist: {}",
                    ca_pem_path.display()
                );
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("CA certificate file not found: {}", ca_pem_path.display()),
                )));
            }

            let cert = std::fs::read_to_string(&server_pem_path)?;
            let key = std::fs::read_to_string(&server_key_path)?;
            let client_ca_cert = std::fs::read_to_string(&ca_pem_path)?;
            let client_ca_cert = Certificate::from_pem(client_ca_cert);
            let server_identity = Identity::from_pem(cert, key);
            let tls_config = ServerTlsConfig::new()
                .identity(server_identity)
                .client_ca_root(client_ca_cert);

            Server::builder().tls_config(tls_config)?
        }
        None => {
            tracing::warn!("No valid TLS configuration found, starting insecure server");
            Server::builder()
        }
    };

    let listener = tokio::net::TcpListener::bind(addr).await?;

    Ok(BoundGrpcServer { server, listener })
}

/// Runs the signatory server
pub async fn start_grpc_server<S, T, I: AsRef<Path>>(
    signatory_loader: T,
    addr: SocketAddr,
    tls_dir: Option<I>,
) -> Result<(), Error>
where
    S: Signatory + Send + Sync + 'static,
    T: SignatoryLoader<S> + 'static,
{
    bind_grpc_server(addr, tls_dir)
        .await?
        .serve(signatory_loader)
        .await
}

async fn serve_with_server<S, T, I, IO, IE>(
    mut server: Server,
    signatory_loader: T,
    incoming: I,
) -> Result<(), Error>
where
    S: Signatory + Send + Sync + 'static,
    T: SignatoryLoader<S> + 'static,
    I: Stream<Item = Result<IO, IE>>,
    IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
    IE: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let version_str = (proto::Constants::SchemaVersion as u8).to_string();
    let version: &'static str = Box::leak(version_str.into_boxed_str());
    server
        .add_service(signatory_server::SignatoryServer::with_interceptor(
            CdkSignatoryServer::new(signatory_loader),
            create_version_check_interceptor(cdk_common::grpc::VERSION_SIGNATORY_HEADER, version),
        ))
        .serve_with_incoming(incoming)
        .await?;
    Ok(())
}

/// Starts the gRPC signatory server with an incoming stream of connections.
pub async fn start_grpc_server_with_incoming<S, T, I, IO, IE>(
    signatory_loader: T,
    incoming: I,
) -> Result<(), Error>
where
    S: Signatory + Send + Sync + 'static,
    T: SignatoryLoader<S> + 'static,
    I: Stream<Item = Result<IO, IE>>,
    IO: AsyncRead + AsyncWrite + Connected + Unpin + Send + 'static,
    IE: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    serve_with_server(Server::builder(), signatory_loader, incoming).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_grpc_server_rejects_occupied_port_and_missing_tls() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = occupied.local_addr().unwrap();

        assert!(matches!(
            bind_grpc_server::<&Path>(addr, None).await,
            Err(Error::Io(_))
        ));
        assert!(matches!(
            bind_grpc_server(
                SocketAddr::from(([127, 0, 0, 1], 0)),
                Some(Path::new("/nonexistent/signatory-tls-dir")),
            )
            .await,
            Err(Error::Io(_))
        ));
    }
}
