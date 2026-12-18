//! Authenticated batch catch-up followed by live SSE for each enrolled issuer.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use bitcoin::secp256k1::XOnlyPublicKey;
use cdk_common::database::mint::{MirrorApply, MirrorCursor};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::nut10::nutroot::LeafType;
use cdk_common::nutxx::{
    BatchRequest, FirehoseResponse, FirehoseUrls, ProofStateEvent, Reserve, SequenceRange,
};
use cdk_common::{
    CurrencyUnit, Id, KeySetVersion, KeysResponse, KeysetResponse, MintInfo, SecretKey, State,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::task::{AbortHandle, JoinSet};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{Error, Mint};

const RETRY_DELAY: Duration = Duration::from_secs(2);
const READ_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_EVENT_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Source {
    delegate_url: MintUrl,
    reserve_key: XOnlyPublicKey,
    delay: u16,
    #[serde(default)]
    nominees: Vec<cdk_common::nutxx::Delegate>,
    reserve: Reserve,
    feed_secret: SecretKey,
    leaves: Vec<String>,
    firehose: FirehoseUrls,
}

/// Operator-approved identity, policy, and keysets for a single primary mint.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DelegateEnrollment {
    /// The pinned issuer URL used for proof hashing and key discovery.
    pub issuer: MintUrl,
    /// This delegate's nominated URL.
    pub delegate_url: MintUrl,
    /// This delegate's nominated x-only reserve public key.
    pub reserve_key: XOnlyPublicKey,
    /// This delegate's agreed delay in blocks.
    pub delay: u16,
    /// The primary's agreed public reserve hints. Chain verification is separate.
    pub reserve: Reserve,
    /// The independent bearer credential provisioned by the primary.
    pub feed_secret: SecretKey,
    /// All spendable Nutroot leaf signals ever permitted for the covered keysets.
    pub historical_leaves: Vec<String>,
    /// Approved full v3 IDs, including earlier unexpired keysets.
    pub keysets: Vec<Id>,
}

impl Mint {
    /// Validate and persist a source under the operator's approved enrollment.
    ///
    /// Repeat with additional keysets to extend existing coverage. The issuer
    /// identity and mirror cursor stay fixed. Reserve authority is separate.
    pub async fn enroll_delegate(&self, enrollment: DelegateEnrollment) -> Result<(), Error> {
        self.enroll_delegate_with_client(enrollment, &client()?)
            .await
    }

    async fn enroll_delegate_with_client(
        &self,
        enrollment: DelegateEnrollment,
        client: &reqwest::Client,
    ) -> Result<(), Error> {
        let DelegateEnrollment {
            issuer,
            delegate_url,
            reserve_key,
            delay,
            reserve,
            feed_secret,
            historical_leaves,
            keysets,
        } = enrollment;
        let origin = checked_url(issuer.join("")?)?;
        checked_url(delegate_url.join("")?)?;
        let feed_key = feed_secret.public_key().x_only_public_key();
        if issuer == delegate_url
            || delay == 0
            || reserve.method != "onchain"
            || feed_key == reserve_key
        {
            return Err(precondition("Invalid delegate enrollment policy"));
        }

        let previous_registration = self.localstore.delegation_source(&issuer).await?;
        let previous: Option<Source> = previous_registration
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        if previous.as_ref().is_some_and(|source| {
            source.delegate_url != delegate_url
                || source.reserve_key != reserve_key
                || source.delay != delay
                || source.reserve != reserve
        }) {
            return Err(precondition(
                "The enrolled reserve policy is fixed for this issuer",
            ));
        }

        let info: MintInfo = request_json(client.get(issuer.join("v1/info")?)).await?;
        let current_leaves = info.nuts.nut10;
        let supported = LeafType::CORE.map(|leaf| leaf.signal());
        let mut leaves: Vec<_> = historical_leaves
            .into_iter()
            .chain(current_leaves.leaves)
            .chain(
                previous
                    .iter()
                    .flat_map(|source| source.leaves.iter().cloned()),
            )
            .map(|leaf| leaf.to_ascii_lowercase())
            .collect();
        leaves.sort_unstable();
        leaves.dedup();
        if !current_leaves.supported
            || [LeafType::Threshold, LeafType::After, LeafType::Hashlock]
                .into_iter()
                .any(|leaf| !leaves.contains(&leaf.signal()))
            || leaves.iter().any(|leaf| !supported.contains(leaf))
        {
            return Err(precondition(
                "Unsupported or unspecified Nutroot leaf coverage",
            ));
        }

        let settings = info
            .nuts
            .nutxx
            .filter(|settings| settings.supported)
            .ok_or_else(|| precondition("Issuer has no active delegation announcement"))?;
        if settings.reserves.as_ref().map(|[hint]| hint) != Some(&reserve)
            || !settings.delegates.iter().any(|delegate| {
                delegate.mint_url == delegate_url
                    && delegate.pubkey == reserve_key.to_string()
                    && delegate.delay == delay
            })
        {
            return Err(precondition(
                "Issuer reserve or nomination does not match enrollment",
            ));
        }
        if settings
            .delegates
            .iter()
            .any(|entry| entry.pubkey == feed_key.to_string())
        {
            return Err(precondition("Feed and reserve keys must be distinct"));
        }
        if previous.as_ref().is_some_and(|source| {
            !source.nominees.is_empty() && source.nominees != settings.delegates
        }) {
            return Err(precondition(
                "The enrolled nominee policy is fixed for this issuer",
            ));
        }
        let firehose = settings
            .firehose
            .ok_or_else(|| precondition("Issuer has no proof-state feed"))?;
        for endpoint in [&firehose.sse, &firehose.http] {
            let endpoint = checked_url(
                Url::parse(endpoint).map_err(|_| precondition("Invalid firehose URL"))?,
            )?;
            if origin.origin() != endpoint.origin() {
                return Err(precondition(
                    "Firehose endpoints must use the pinned issuer origin",
                ));
            }
        }

        let approved = keysets.into_iter().collect::<HashSet<_>>();
        let advertised: KeysetResponse =
            request_json(client.get(issuer.join("v1/keysets")?)).await?;
        let now = cdk_common::util::unix_time();
        if approved.is_empty()
            || advertised.keysets.iter().any(|keyset| {
                keyset.id.get_version() == KeySetVersion::Version02
                    && keyset.unit != CurrencyUnit::Auth
                    && keyset.final_expiry.is_none_or(|expiry| expiry >= now)
                    && !approved.contains(&keyset.id)
            })
        {
            return Err(precondition(
                "Enrollment must include every unexpired v3 keyset",
            ));
        }
        if approved.iter().any(|id| self.get_keyset_info(id).is_some()) {
            return Err(Error::DelegationKeyset);
        }

        let mut verified = Vec::with_capacity(approved.len());
        for id in approved {
            let metadata = advertised
                .keysets
                .iter()
                .find(|keyset| keyset.id == id)
                .ok_or(Error::DelegationKeyset)?;
            let route = format!("v1/keys/{id}");
            let response: KeysResponse = request_json(client.get(issuer.join(&route)?)).await?;
            let [mut keyset]: [_; 1] = response
                .keysets
                .try_into()
                .map_err(|_| Error::DelegationKeyset)?;
            if keyset.id != id
                || id.get_version() != KeySetVersion::Version02
                || keyset.unit != CurrencyUnit::Sat
                || keyset.unit != metadata.unit
                || keyset.input_fee_ppk != metadata.input_fee_ppk
                || keyset.final_expiry != metadata.final_expiry
                || keyset.keys.is_empty()
            {
                return Err(precondition(
                    "Invalid or unsupported delegated keyset metadata",
                ));
            }
            keyset.verify_id()?;
            // Activation is mutable on the issuer and is not verification material.
            keyset.active = None;
            verified.push(keyset);
        }
        verified.sort_unstable_by_key(|keyset| keyset.id);

        let source = Source {
            delegate_url,
            reserve_key,
            delay,
            nominees: settings.delegates,
            reserve,
            feed_secret,
            leaves,
            firehose,
        };
        let result = page(client, &source, 0).await?;
        if result.latest < -1
            || result.events.first().map(|event| event.seq) != (result.latest >= 0).then_some(0)
            || !valid_page(&result)
        {
            return Err(precondition("Incomplete proof-state bootstrap"));
        }
        if !self
            .localstore
            .enroll_source(
                &issuer,
                &serde_json::to_string(&source)?,
                previous_registration.as_deref(),
                &verified,
            )
            .await?
        {
            return Err(Error::DelegationKeyset);
        }
        Ok(())
    }

    pub(in crate::mint) async fn reserve_nomination(
        &self,
        issuer: &MintUrl,
        delegate: &MintUrl,
        internal_key: XOnlyPublicKey,
    ) -> Result<(Reserve, Vec<cdk_common::nutxx::Delegate>), Error> {
        let encoded = self
            .localstore
            .delegation_source(issuer)
            .await?
            .ok_or_else(|| precondition("Enroll the issuer's feed first"))?;
        let source: Source = serde_json::from_str(&encoded)?;
        if source.feed_secret.public_key().x_only_public_key() == internal_key {
            return Err(precondition("Feed and reserve keys must be distinct"));
        }
        if &source.delegate_url != delegate {
            return Err(precondition(
                "Reserve delegate differs from the issuer enrollment",
            ));
        }
        Ok((source.reserve, source.nominees))
    }

    pub(in crate::mint) async fn check_nominee_coverage(&self, id: Id) -> Result<(), Error> {
        let enrollment = self
            .firehose_enrollment()
            .await?
            .ok_or_else(|| precondition("Primary mint has no firehose enrollment"))?;
        self.check_nominee_coverage_with_client(id, &enrollment, &client()?)
            .await
    }

    async fn check_nominee_coverage_with_client(
        &self,
        id: Id,
        enrollment: &super::super::FirehoseEnrollment,
        client: &reqwest::Client,
    ) -> Result<(), Error> {
        for nominee in &enrollment.delegates {
            checked_url(nominee.delegate.mint_url.join("")?)?;
            let info: MintInfo =
                request_json(client.get(nominee.delegate.mint_url.join("v1/info")?)).await?;
            if !info.nuts.nutxx.is_some_and(|settings| {
                settings.supported
                    && settings.delegate_for.iter().any(|source| {
                        source.mint_url == enrollment.mint_url && source.keysets.contains(&id)
                    })
            }) {
                return Err(precondition(
                    "Every nominee must enroll this keyset before activation",
                ));
            }
        }
        Ok(())
    }

    pub(in crate::mint) async fn run_delegation(self: Arc<Self>, shutdown: CancellationToken) {
        let Ok(client) = client() else {
            tracing::error!("Failed to initialize delegate HTTP client");
            shutdown.cancelled().await;
            return;
        };
        self.run_delegation_with_client(shutdown, client).await;
    }

    async fn run_delegation_with_client(
        self: Arc<Self>,
        shutdown: CancellationToken,
        client: reqwest::Client,
    ) {
        let mut workers = JoinSet::new();
        let mut running = HashMap::<MintUrl, (String, AbortHandle)>::new();
        let mut poll = tokio::time::interval(RETRY_DELAY);
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(result) = workers.join_next_with_id() => {
                    let id = match result {
                        Ok((id, ())) => id,
                        Err(error) => {
                            if error.is_panic() {
                                tracing::error!(%error, "Delegate mirror worker failed");
                            }
                            error.id()
                        }
                    };
                    running.retain(|_, (_, handle)| handle.id() != id);
                }
                _ = poll.tick() => {
                    let sources = match self.localstore.delegation_sources().await {
                        Ok(sources) => sources,
                        Err(error) => {
                            tracing::warn!(%error, "Could not read delegated issuers");
                            continue;
                        }
                    };
                    for (issuer, registration) in sources {
                        if let Some((old, handle)) = running.get(&issuer) {
                            if old == &registration {
                                continue;
                            }
                            handle.abort();
                        }
                        let Ok(source) = serde_json::from_str(&registration) else {
                            tracing::error!(%issuer, "Invalid stored delegate enrollment");
                            continue;
                        };
                        let client = client.clone();
                        let mint = self.clone();
                        let worker_issuer = issuer.clone();
                        let worker_registration = registration.clone();
                        let handle = workers.spawn(async move {
                            mint.follow_source(&client, &worker_issuer, &source, &worker_registration).await;
                        });
                        running.insert(issuer, (registration, handle));
                    }
                }
            }
        }
        workers.shutdown().await;
    }

    async fn follow_source(
        &self,
        client: &reqwest::Client,
        issuer: &MintUrl,
        source: &Source,
        registration: &str,
    ) {
        loop {
            match self.replicate(client, issuer, source, registration).await {
                Ok(false) => std::future::pending::<()>().await,
                Ok(true) => {}
                Err(error) => tracing::warn!(%issuer, %error, "Delegate mirror reconnecting"),
            }
            tokio::time::sleep(RETRY_DELAY).await;
        }
    }

    async fn replicate(
        &self,
        client: &reqwest::Client,
        issuer: &MintUrl,
        source: &Source,
        registration: &str,
    ) -> Result<bool, Error> {
        let mut cursor = self.localstore.mirror_cursor(issuer).await?;
        if cursor.suspended {
            return Ok(false);
        }
        // Verify one overlapping event on reconnect. Subsequent pages start
        // after the last returned event, even when the peer caps pages at one.
        let mut from = cursor.seq.max(0);
        loop {
            let page = page(client, source, from).await?;
            if !valid_page(&page)
                || page.latest < cursor.seq
                || (page.latest >= 0 && page.events.first().map(|e| e.seq) != Some(from))
            {
                self.localstore.suspend_mirror(issuer, registration).await?;
                return Ok(false);
            }
            let last = page.events.last().map_or(-1, |event| event.seq);
            match self
                .localstore
                .apply_mirror_events(issuer, registration, &page.events, last == page.latest)
                .await?
            {
                MirrorApply::Applied(committed) => cursor = committed,
                MirrorApply::Gap => return Ok(true),
                MirrorApply::Suspended | MirrorApply::RegistrationChanged => return Ok(false),
            }
            if last == page.latest {
                break;
            }
            from = last + 1;
        }

        self.stream(client, issuer, source, cursor, registration)
            .await
    }

    async fn stream(
        &self,
        client: &reqwest::Client,
        issuer: &MintUrl,
        source: &Source,
        cursor: MirrorCursor,
        registration: &str,
    ) -> Result<bool, Error> {
        let mut request = client
            .get(&source.firehose.sse)
            .bearer_auth(source.feed_secret.to_secret_hex())
            .header(reqwest::header::ACCEPT, "text/event-stream");
        if cursor.seq >= 0 {
            request = request.header("Last-Event-ID", cursor.seq);
        }
        let mut response = send(request).await?;
        if !response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(';').next() == Some("text/event-stream"))
        {
            return Err(precondition("Invalid proof-state stream content type"));
        }
        let mut frame = Frame::default();
        let mut line = Vec::new();
        let mut last_cr = false;
        let mut first_line = true;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| precondition("Proof-state stream interrupted"))?
        {
            for byte in chunk {
                if std::mem::take(&mut last_cr) && byte == b'\n' {
                    continue;
                }
                if byte == b'\r' || byte == b'\n' {
                    last_cr = byte == b'\r';
                    if first_line {
                        first_line = false;
                        if line.starts_with(&[0xef, 0xbb, 0xbf]) {
                            line.drain(..3);
                        }
                    }
                    if line.is_empty() {
                        match std::mem::take(&mut frame).event()? {
                            StreamEvent::Ignore => {}
                            StreamEvent::Reset => return Ok(true),
                            StreamEvent::Proof(event) => {
                                match self
                                    .localstore
                                    .apply_mirror_events(issuer, registration, &[event], false)
                                    .await?
                                {
                                    MirrorApply::Applied(_) => {}
                                    MirrorApply::Gap => return Ok(true),
                                    MirrorApply::Suspended | MirrorApply::RegistrationChanged => {
                                        return Ok(false)
                                    }
                                }
                            }
                        }
                    } else {
                        frame.push(&line)?;
                        line.clear();
                    }
                } else {
                    if line.len() == MAX_EVENT_BYTES {
                        return Err(precondition("Proof-state stream line too large"));
                    }
                    line.push(byte);
                }
            }
        }
        Ok(true)
    }
}

fn client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(READ_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .map_err(|_| precondition("Failed to initialize delegate HTTP client"))
}

fn precondition(message: &str) -> Error {
    Error::Custom(message.to_owned())
}

fn checked_url(url: Url) -> Result<Url, Error> {
    if url.scheme() != "https"
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
    {
        return Err(precondition(
            "Expected an HTTPS URL without userinfo, query or fragment",
        ));
    }
    Ok(url)
}

async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response, Error> {
    // Request errors can include URLs. Return only a fixed message or status.
    let response = request
        .send()
        .await
        .map_err(|_| precondition("Delegate HTTP request failed"))?;
    if !response.status().is_success() {
        return Err(Error::Custom(format!(
            "Delegate HTTP status {}",
            response.status()
        )));
    }
    Ok(response)
}

async fn request_json<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T, Error> {
    let mut response = send(request.timeout(READ_TIMEOUT)).await?;
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| precondition("Delegate HTTP response interrupted"))?
    {
        if body.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(precondition("Delegate HTTP response too large"));
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| precondition("Invalid delegate HTTP response"))
}

async fn page(
    client: &reqwest::Client,
    source: &Source,
    from: i64,
) -> Result<FirehoseResponse, Error> {
    request_json(
        client
            .post(&source.firehose.http)
            .bearer_auth(source.feed_secret.to_secret_hex())
            .json(&BatchRequest {
                ranges: vec![SequenceRange { from, to: None }],
                indexes: vec![],
            }),
    )
    .await
}

fn valid_event(event: &ProofStateEvent) -> bool {
    event.seq >= 0
        && event.proof_hash.len() == 64
        && event
            .proof_hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && matches!(event.state, State::Unspent | State::Pending | State::Spent)
}

fn valid_page(page: &FirehoseResponse) -> bool {
    page.latest >= -1
        && page
            .events
            .iter()
            .all(|event| valid_event(event) && event.seq <= page.latest)
        && page
            .events
            .windows(2)
            .all(|events| events[0].seq.checked_add(1) == Some(events[1].seq))
}

#[derive(Default)]
struct Frame {
    kind: Vec<u8>,
    id: Vec<u8>,
    data: Vec<u8>,
}

enum StreamEvent {
    Ignore,
    Reset,
    Proof(ProofStateEvent),
}

impl Frame {
    fn push(&mut self, line: &[u8]) -> Result<(), Error> {
        let split = line
            .iter()
            .position(|&byte| byte == b':')
            .unwrap_or(line.len());
        let field = &line[..split];
        let value = line.get(split + 1..).unwrap_or_default();
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match field {
            b"id" => self.id = value.to_vec(),
            b"event" => self.kind = value.to_vec(),
            b"data" => {
                if self.data.len() + value.len() >= MAX_EVENT_BYTES {
                    return Err(precondition("Proof-state stream event too large"));
                }
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
            _ => {}
        }
        Ok(())
    }

    fn event(self) -> Result<StreamEvent, Error> {
        match self.kind.as_slice() {
            b"reset" => Ok(StreamEvent::Reset),
            b"proof_state" => {
                let event: ProofStateEvent = serde_json::from_slice(&self.data)
                    .map_err(|_| precondition("Invalid proof-state event"))?;
                let id = std::str::from_utf8(&self.id)
                    .ok()
                    .and_then(|id| id.parse().ok());
                if !valid_event(&event) || id != Some(event.seq) {
                    return Err(precondition("Invalid proof-state event sequence or state"));
                }
                Ok(StreamEvent::Proof(event))
            }
            _ => Ok(StreamEvent::Ignore),
        }
    }
}

#[cfg(test)]
mod tests;
