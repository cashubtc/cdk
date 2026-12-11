//! Mock and delaying federation transports, temp SQLite DB guard, and small helpers.

use super::fixtures_prelude::*;

#[derive(Debug, Default)]
pub struct MockFederationTransportState {
    pub status_response: Option<FederationPeerStatus>,
    pub checkpoint_summary_response:
        Option<(FederationCheckpointSummaryResponse, MemberConfigPrivate)>,
    pub submit_response: Option<FederationSubmitOperationResponse>,
    pub aleph_bft_network_message_response: Option<FederationAlephBftNetworkMessageResponse>,
    pub aleph_bft_network_message_delays: VecDeque<Duration>,
    pub aleph_bft_network_message_status_error: Option<(u16, String)>,
    pub dkg_setup_responses: VecDeque<FederationDkgSetupResponse>,
    pub aleph_bft_backup_responses:
        VecDeque<(FederationAlephBftBackupResponse, MemberConfigPrivate)>,
    pub catch_up_responses: VecDeque<FederationJournalCatchUpResponse>,
    pub status_requests: Vec<FederationSignedRequest<FederationPeerStatusRequest>>,
    pub checkpoint_summary_requests:
        Vec<FederationSignedRequest<FederationCheckpointSummaryRequest>>,
    pub dkg_commitment_requests: Vec<FederationSignedRequest<FederationDkgCommitmentRequest>>,
    pub dkg_reveal_requests: Vec<FederationSignedRequest<FederationDkgRevealRequest>>,
    pub dkg_secret_share_requests: Vec<FederationSignedRequest<FederationDkgSecretShareRequest>>,
    pub dkg_transcript_signature_requests:
        Vec<FederationSignedRequest<FederationDkgTranscriptSignatureRequest>>,
    pub submitted_operations: Vec<FederationSignedRequest<FederationSubmitOperationRequest>>,
    pub aleph_bft_network_message_requests:
        Vec<FederationSignedRequest<FederationAlephBftNetworkMessageRequest>>,
    pub aleph_bft_backup_requests: Vec<FederationSignedRequest<FederationAlephBftBackupRequest>>,
    pub catch_up_requests: Vec<FederationSignedRequest<FederationJournalCatchUpRequest>>,
}

#[derive(Debug, Clone, Default)]
pub struct MockFederationTransport {
    pub state: Arc<Mutex<MockFederationTransportState>>,
    pub aleph_bft_network_message_changed: Arc<tokio::sync::Notify>,
}

#[derive(Debug, Clone)]
pub struct DelayTransport {
    pub delay: Duration,
    pub request_started: Option<Arc<tokio::sync::Notify>>,
}

impl DelayTransport {
    pub fn signal_request_started(&self) {
        if let Some(request_started) = &self.request_started {
            request_started.notify_one();
        }
    }
}

impl Default for DelayTransport {
    fn default() -> Self {
        Self {
            delay: Duration::from_secs(60),
            request_started: None,
        }
    }
}

#[derive(Debug)]
pub struct TempMintDbFile {
    path: String,
}

impl TempMintDbFile {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir()
            .join(format!("{name}-{}.sqlite", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .to_string();

        Self { path }
    }

    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for TempMintDbFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(format!("{}-shm", self.path));
        let _ = std::fs::remove_file(format!("{}-wal", self.path));
    }
}

impl MockFederationTransport {
    pub fn with_status_response(self, response: FederationPeerStatus) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .status_response = Some(response);
        self
    }

    #[cfg(feature = "prometheus")]
    pub fn with_checkpoint_summary_response(
        self,
        response: FederationCheckpointSummaryResponse,
        signer: MemberConfigPrivate,
    ) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .checkpoint_summary_response = Some((response, signer));
        self
    }

    pub fn with_submit_response(self, response: FederationSubmitOperationResponse) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .submit_response = Some(response);
        self
    }

    pub fn with_aleph_bft_network_message_response(
        self,
        response: FederationAlephBftNetworkMessageResponse,
    ) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .aleph_bft_network_message_response = Some(response);
        self
    }

    pub fn with_dkg_setup_response(self, response: FederationDkgSetupResponse) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .dkg_setup_responses
            .push_back(response);
        self
    }

    pub fn with_catch_up_response(self, response: FederationJournalCatchUpResponse) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .catch_up_responses
            .push_back(response);
        self
    }

    pub fn with_aleph_bft_backup_response(
        self,
        response: FederationAlephBftBackupResponse,
        signer: MemberConfigPrivate,
    ) -> Self {
        self.state
            .lock()
            .expect("mock transport lock")
            .aleph_bft_backup_responses
            .push_back((response, signer));
        self
    }

    pub fn status_requests(&self) -> Vec<FederationSignedRequest<FederationPeerStatusRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .status_requests
            .clone()
    }

    #[cfg(feature = "prometheus")]
    pub fn checkpoint_summary_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationCheckpointSummaryRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .checkpoint_summary_requests
            .clone()
    }

    pub fn dkg_commitment_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationDkgCommitmentRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .dkg_commitment_requests
            .clone()
    }

    pub fn dkg_reveal_requests(&self) -> Vec<FederationSignedRequest<FederationDkgRevealRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .dkg_reveal_requests
            .clone()
    }

    pub fn dkg_secret_share_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationDkgSecretShareRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .dkg_secret_share_requests
            .clone()
    }

    pub fn dkg_transcript_signature_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationDkgTranscriptSignatureRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .dkg_transcript_signature_requests
            .clone()
    }

    pub fn submitted_operations(
        &self,
    ) -> Vec<FederationSignedRequest<FederationSubmitOperationRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .submitted_operations
            .clone()
    }

    pub fn aleph_bft_network_message_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationAlephBftNetworkMessageRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .aleph_bft_network_message_requests
            .clone()
    }

    pub async fn wait_for_aleph_bft_network_message_request_matching<F>(
        &self,
        matches: F,
    ) -> FederationSignedRequest<FederationAlephBftNetworkMessageRequest>
    where
        F: Fn(&FederationSignedRequest<FederationAlephBftNetworkMessageRequest>) -> bool,
    {
        loop {
            let changed = self
                .aleph_bft_network_message_changed
                .clone()
                .notified_owned();
            if let Some(request) = self
                .aleph_bft_network_message_requests()
                .into_iter()
                .find(|request| matches(request))
            {
                return request;
            }
            changed.await;
        }
    }

    pub fn catch_up_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationJournalCatchUpRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .catch_up_requests
            .clone()
    }

    pub fn aleph_bft_backup_requests(
        &self,
    ) -> Vec<FederationSignedRequest<FederationAlephBftBackupRequest>> {
        self.state
            .lock()
            .expect("mock transport lock")
            .aleph_bft_backup_requests
            .clone()
    }
}

#[async_trait]
impl Transport for DelayTransport {
    fn with_proxy(
        &mut self,
        _proxy: url::Url,
        _host_matcher: Option<&str>,
        _accept_invalid_certs: bool,
    ) -> Result<(), HttpError> {
        Ok(())
    }

    async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, HttpError> {
        Ok(Vec::new())
    }

    async fn http_get(
        &self,
        _url: url::Url,
        _auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        self.signal_request_started();
        time::sleep(self.delay).await;
        Err(HttpError::Other("delayed raw GET completed".to_string()))
    }

    async fn http_post<P>(
        &self,
        _url: url::Url,
        _auth_token: Option<AuthToken>,
        _payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        self.signal_request_started();
        time::sleep(self.delay).await;
        Err(HttpError::Other("delayed POST completed".to_string()))
    }

    async fn http_post_form<P>(
        &self,
        _url: url::Url,
        _auth_token: Option<AuthToken>,
        _payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        self.signal_request_started();
        time::sleep(self.delay).await;
        Err(HttpError::Other(
            "delayed raw form POST completed".to_string(),
        ))
    }
}

#[async_trait]
impl Transport for MockFederationTransport {
    fn with_proxy(
        &mut self,
        _proxy: url::Url,
        _host_matcher: Option<&str>,
        _accept_invalid_certs: bool,
    ) -> Result<(), HttpError> {
        Ok(())
    }

    async fn resolve_dns_txt(&self, _domain: &str) -> Result<Vec<String>, HttpError> {
        Ok(Vec::new())
    }

    async fn http_get(
        &self,
        url: url::Url,
        _auth: Option<AuthToken>,
    ) -> Result<RawResponse, HttpError> {
        Err(HttpError::Other(format!(
            "unexpected raw GET path {}",
            url.path()
        )))
    }

    async fn http_post<P>(
        &self,
        url: url::Url,
        _auth_token: Option<AuthToken>,
        payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        if url
            .path()
            .ends_with("/federation/v1/aleph-bft/messages/batch")
        {
            let request = serde_json::from_value::<
                FederationSignedRequest<FederationAlephBftNetworkMessageBatchRequest>,
            >(serde_json::to_value(payload)?)?;
            let batch_len = request.payload.encoded_messages.len();
            let (response, status_error, delay) = {
                let mut state = self.state.lock().expect("mock transport lock");
                for encoded_message in &request.payload.encoded_messages {
                    state
                        .aleph_bft_network_message_requests
                        .push(FederationSignedRequest {
                            version: request.version,
                            federation_id: request.federation_id,
                            sender: request.sender,
                            receiver: request.receiver,
                            sequence: request.sequence,
                            kind: FederationRestMessageKind::AlephBftNetworkMessage,
                            body_hash: request.body_hash,
                            payload: FederationAlephBftNetworkMessageRequest {
                                session_id: request.payload.session_id,
                                encoded_message: encoded_message.clone(),
                            },
                            signature: request.signature,
                        });
                }
                (
                    state.aleph_bft_network_message_response.clone(),
                    state.aleph_bft_network_message_status_error.clone(),
                    state
                        .aleph_bft_network_message_delays
                        .pop_front()
                        .unwrap_or_default(),
                )
            };
            self.aleph_bft_network_message_changed.notify_waiters();
            if !delay.is_zero() {
                time::sleep(delay).await;
            }
            if let Some((status, message)) = status_error {
                return Err(HttpError::Status { status, message });
            }
            let response = response.ok_or_else(|| {
                HttpError::Other("missing AlephBFT network-message response".to_string())
            })?;
            return json_response(FederationAlephBftNetworkMessageBatchResponse::new(
                response.federation_id,
                response.session_id,
                batch_len,
            ));
        }

        if url.path().ends_with("/federation/v1/aleph-bft/messages") {
            let request = serde_json::from_value::<
                FederationSignedRequest<FederationAlephBftNetworkMessageRequest>,
            >(serde_json::to_value(payload)?)?;
            let (response, status_error, delay) = {
                let mut state = self.state.lock().expect("mock transport lock");
                state.aleph_bft_network_message_requests.push(request);
                (
                    state.aleph_bft_network_message_response.clone(),
                    state.aleph_bft_network_message_status_error.clone(),
                    state
                        .aleph_bft_network_message_delays
                        .pop_front()
                        .unwrap_or_default(),
                )
            };
            self.aleph_bft_network_message_changed.notify_waiters();
            if !delay.is_zero() {
                time::sleep(delay).await;
            }
            if let Some((status, message)) = status_error {
                return Err(HttpError::Status { status, message });
            }
            let response = response.ok_or_else(|| {
                HttpError::Other("missing AlephBFT network-message response".to_string())
            })?;
            return json_response(response);
        }

        let mut state = self.state.lock().expect("mock transport lock");
        match url.path() {
            path if path.ends_with("/federation/v1/status") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationPeerStatusRequest>,
                >(serde_json::to_value(payload)?)?;
                state.status_requests.push(request);
                let response = state
                    .status_response
                    .clone()
                    .ok_or_else(|| HttpError::Other("missing status response".to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/checkpoints/summary") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationCheckpointSummaryRequest>,
                >(serde_json::to_value(payload)?)?;
                state.checkpoint_summary_requests.push(request.clone());
                let (response, signer) =
                    state.checkpoint_summary_response.clone().ok_or_else(|| {
                        HttpError::Other("missing checkpoint summary response".to_string())
                    })?;
                let response = FederationSignedRequest::new_signed(
                    request.federation_id,
                    request.sender,
                    request.sequence,
                    FederationRestMessageKind::CheckpointSummary,
                    response,
                    &signer,
                )
                .map_err(|err| HttpError::Other(err.to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/dkg/commitments") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationDkgCommitmentRequest>,
                >(serde_json::to_value(payload)?)?;
                state.dkg_commitment_requests.push(request);
                let response = state
                    .dkg_setup_responses
                    .pop_front()
                    .ok_or_else(|| HttpError::Other("missing DKG setup response".to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/dkg/reveals") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationDkgRevealRequest>,
                >(serde_json::to_value(payload)?)?;
                state.dkg_reveal_requests.push(request);
                let response = state
                    .dkg_setup_responses
                    .pop_front()
                    .ok_or_else(|| HttpError::Other("missing DKG setup response".to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/dkg/secret-shares") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationDkgSecretShareRequest>,
                >(serde_json::to_value(payload)?)?;
                state.dkg_secret_share_requests.push(request);
                let response = state
                    .dkg_setup_responses
                    .pop_front()
                    .ok_or_else(|| HttpError::Other("missing DKG setup response".to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/dkg/transcript-signatures") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationDkgTranscriptSignatureRequest>,
                >(serde_json::to_value(payload)?)?;
                state.dkg_transcript_signature_requests.push(request);
                let response = state
                    .dkg_setup_responses
                    .pop_front()
                    .ok_or_else(|| HttpError::Other("missing DKG setup response".to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/operations") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationSubmitOperationRequest>,
                >(serde_json::to_value(payload)?)?;
                state.submitted_operations.push(request);
                let response = state
                    .submit_response
                    .clone()
                    .ok_or_else(|| HttpError::Other("missing submit response".to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/aleph-bft/backup") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationAlephBftBackupRequest>,
                >(serde_json::to_value(payload)?)?;
                state.aleph_bft_backup_requests.push(request.clone());
                let (response, signer) =
                    state
                        .aleph_bft_backup_responses
                        .pop_front()
                        .ok_or_else(|| {
                            HttpError::Other("missing AlephBFT backup response".to_string())
                        })?;
                let response = FederationSignedRequest::new_signed(
                    request.federation_id,
                    request.sender,
                    request.sequence,
                    FederationRestMessageKind::AlephBftBackup,
                    response,
                    &signer,
                )
                .map_err(|err| HttpError::Other(err.to_string()))?;
                json_response(response)
            }
            path if path.ends_with("/federation/v1/journal") => {
                let request = serde_json::from_value::<
                    FederationSignedRequest<FederationJournalCatchUpRequest>,
                >(serde_json::to_value(payload)?)?;
                state.catch_up_requests.push(request);
                let response = state
                    .catch_up_responses
                    .pop_front()
                    .ok_or_else(|| HttpError::Other("missing catch-up response".to_string()))?;
                json_response(response)
            }
            path => Err(HttpError::Other(format!("unexpected POST path {path}"))),
        }
    }

    async fn http_post_form<P>(
        &self,
        url: url::Url,
        _auth_token: Option<AuthToken>,
        _payload: &P,
    ) -> Result<RawResponse, HttpError>
    where
        P: Serialize + Send + Sync,
    {
        Err(HttpError::Other(format!(
            "unexpected raw form POST path {}",
            url.path()
        )))
    }
}

pub fn json_response<T>(value: T) -> Result<RawResponse, HttpError>
where
    T: Serialize,
{
    Ok(RawResponse::new(200, serde_json::to_vec(&value)?))
}

pub fn zero_aleph_bft_unit_cursor(config: &FederationConfig) -> BTreeMap<MemberId, u64> {
    config
        .members
        .keys()
        .copied()
        .map(|member| (member, 0))
        .collect()
}
