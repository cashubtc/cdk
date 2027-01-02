use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, Generate, KeyInit, Nonce};
use aes_gcm::{Aes256Gcm, Key};
use async_trait::async_trait;
use bitcoin::bip32::DerivationPath;
use bitcoin::secp256k1::rand::rngs::OsRng;
use bitcoin::secp256k1::rand::RngCore;
use cdk_common::auth::oidc::OidcClient;
use cdk_common::common::ProofInfo;
use cdk_common::database::wallet::Database;
use cdk_common::database::{BalanceKeysetFilter, Error as DatabaseError, KVStoreDatabase};
use cdk_common::mint_url::MintUrl;
use cdk_common::nuts::{
    CurrencyUnit, Id, KeySet, KeySetInfo, Keys, MintInfo, PublicKey, SpendingConditions, State,
};
use cdk_common::redact::url_for_logs;
use cdk_common::secret::Secret;
use cdk_common::util::hex;
use cdk_common::wallet::{
    self, MintQuote, Transaction, TransactionDirection, TransactionId, TransactionStatus,
    WalletSaga,
};
use reqwest::{Client, StatusCode};
use scrypt::Params as ScryptParams;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use url::Url;

use crate::Error;

#[rustfmt::skip]
mod migrations {
    include!(concat!(env!("OUT_DIR"), "/migrations_supabase.rs"));
}

/// Returns the concatenated SQL of all migration files.
///
/// Operators can use this to set up the database manually via the Supabase
/// Dashboard SQL editor or `supabase db push`.
pub(crate) fn get_schema_sql_inner() -> String {
    migrations::MIGRATIONS
        .iter()
        .map(|(_, _, sql)| *sql)
        .collect::<Vec<&str>>()
        .join("\n\n")
}

/// URL-encode a value for use in query parameters
fn url_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Deduplicate proofs by `y` before a PostgreSQL multi-row `ON CONFLICT DO UPDATE`.
///
/// Keeps the last entry per `y` and preserves the latest non-`None` `derivation_index`
/// to match `COALESCE(EXCLUDED.derivation_index, existing.derivation_index)`.
fn dedupe_proofs_for_upsert(added: Vec<ProofInfo>) -> Vec<ProofInfo> {
    if added.len() <= 1 {
        return added;
    }

    let mut last_idx_by_y: HashMap<PublicKey, usize> = HashMap::with_capacity(added.len());
    for (idx, p) in added.iter().enumerate() {
        last_idx_by_y.insert(p.y, idx);
    }

    if last_idx_by_y.len() == added.len() {
        return added;
    }

    let mut latest_derivation_index: HashMap<PublicKey, u32> = HashMap::new();
    let mut deduped = Vec::with_capacity(last_idx_by_y.len());
    for (idx, mut p) in added.into_iter().enumerate() {
        if last_idx_by_y.get(&p.y) == Some(&idx) {
            if p.derivation_index.is_none() {
                p.derivation_index = latest_derivation_index.remove(&p.y);
            }
            deduped.push(p);
        } else if let Some(derivation_index) = p.derivation_index {
            latest_derivation_index.insert(p.y, derivation_index);
        }
    }

    deduped
}

const ENCRYPTION_METADATA_VERSION: i64 = 1;
const ENCRYPTION_KDF: &str = "scrypt";
const ENCRYPTION_SALT_BYTES: usize = 16;
const ENCRYPTION_KEY_BYTES: usize = 32;
const SCRYPT_LOG_N: u8 = 15;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;

/// Decode JWT expiration from token string (without verification)
fn decode_jwt_expiry(token: &str) -> Option<u64> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let payload_part = parts[1];

    use bitcoin::base64::engine::general_purpose;
    use bitcoin::base64::Engine as _;

    let decoded = general_purpose::URL_SAFE_NO_PAD.decode(payload_part).ok()?;

    #[derive(Deserialize)]
    struct Claims {
        exp: Option<u64>,
    }

    let claims: Claims = serde_json::from_slice(&decoded).ok()?;
    claims.exp
}

/// Authentication provider for Supabase
///
/// This enum abstracts the token refresh logic for different authentication methods.
#[derive(Debug, Clone)]
pub enum AuthProvider {
    /// No authentication provider - uses API key only, no automatic token refresh
    None,
    /// Supabase Auth (GoTrue) - uses Supabase's built-in authentication
    ///
    /// Token refresh uses `POST /auth/v1/token` with `grant_type=refresh_token`
    SupabaseAuth,
    /// External OIDC provider - uses standard OIDC discovery and token endpoint
    Oidc(OidcClient),
}

/// Response from Supabase Auth token refresh
#[derive(Deserialize)]
struct SupabaseTokenResponse {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<i64>,
    #[serde(skip)]
    _token_type: (),
}

impl fmt::Debug for SupabaseTokenResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupabaseTokenResponse")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// Supabase wallet database implementation
///
/// This database uses two types of authentication:
/// - `api_key`: The Supabase project API key (required, used in `apikey` header)
/// - `jwt_token`: An optional JWT token for user authentication (used in `Authorization: Bearer` header)
///
/// When `jwt_token` is set, requests will include both headers:
/// - `apikey: <api_key>`
/// - `Authorization: Bearer <jwt_token>`
///
/// When `jwt_token` is not set, the `api_key` is used for both headers (legacy behavior).
///
/// ## Authentication Providers
///
/// The database supports multiple authentication providers via [`AuthProvider`]:
/// - **None**: No automatic token refresh, use API key only
/// - **SupabaseAuth**: Uses Supabase's GoTrue API for token refresh
/// - **Oidc**: Uses an external OIDC provider for token refresh
#[derive(Clone)]
pub struct SupabaseWalletDatabase {
    url: Url,
    api_key: String,
    jwt_token: Arc<RwLock<Option<String>>>,
    refresh_token: Arc<RwLock<Option<String>>>,
    token_expiration: Arc<RwLock<Option<u64>>>,
    auth_provider: Arc<RwLock<AuthProvider>>,
    client: Client,
    encryption_key: Arc<RwLock<Option<Key<Aes256Gcm>>>>,
}

impl fmt::Debug for SupabaseWalletDatabase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupabaseWalletDatabase")
            .field("url", &url_for_logs(self.url.as_str()))
            .field("api_key", &"[REDACTED]")
            .field("jwt_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("token_expiration", &"[REDACTED]")
            .field("auth_provider", &"[REDACTED]")
            .field("client", &"Client")
            .field("encryption_key", &"[REDACTED]")
            .finish()
    }
}

impl SupabaseWalletDatabase {
    /// Create a new SupabaseWalletDatabase with API key only (legacy behavior)
    ///
    /// No automatic token refresh is configured.
    ///
    /// **Note**: This does NOT run or check migrations automatically. After
    /// authentication, call [`Self::check_schema_compatibility`] to verify the
    /// database schema is ready. Migrations must be run separately by an
    /// administrator: see [`Self::get_schema_sql`] or use `supabase db push`.
    pub async fn new(url: Url, api_key: String) -> Result<Self, Error> {
        Ok(Self {
            url,
            api_key,
            jwt_token: Arc::new(RwLock::new(None)),
            refresh_token: Arc::new(RwLock::new(None)),
            token_expiration: Arc::new(RwLock::new(None)),
            auth_provider: Arc::new(RwLock::new(AuthProvider::None)),
            client: Client::new(),
            encryption_key: Arc::new(RwLock::new(None)),
        })
    }

    /// Create a new SupabaseWalletDatabase with Supabase Auth for token refresh
    ///
    /// This uses Supabase's built-in GoTrue authentication system.
    /// Token refresh uses `POST /auth/v1/token` with `grant_type=refresh_token`.
    ///
    /// **Note**: This does NOT run or check migrations automatically. After
    /// authentication, call [`Self::check_schema_compatibility`] to verify the
    /// database schema is ready. Migrations must be run separately by an
    /// administrator: see [`Self::get_schema_sql`] or use `supabase db push`.
    pub async fn with_supabase_auth(url: Url, api_key: String) -> Result<Self, Error> {
        Ok(Self {
            url,
            api_key,
            jwt_token: Arc::new(RwLock::new(None)),
            refresh_token: Arc::new(RwLock::new(None)),
            token_expiration: Arc::new(RwLock::new(None)),
            auth_provider: Arc::new(RwLock::new(AuthProvider::SupabaseAuth)),
            client: Client::new(),
            encryption_key: Arc::new(RwLock::new(None)),
        })
    }

    /// Create a new SupabaseWalletDatabase with external OIDC client for auth
    ///
    /// This uses an external OIDC provider (e.g., Keycloak, Auth0) for token refresh.
    /// The OIDC provider must be configured in Supabase to validate the JWTs.
    ///
    /// **Note**: This does NOT run or check migrations automatically. After
    /// authentication, call [`Self::check_schema_compatibility`] to verify the
    /// database schema is ready. Migrations must be run separately by an
    /// administrator: see [`Self::get_schema_sql`] or use `supabase db push`.
    pub async fn with_oidc(
        url: Url,
        api_key: String,
        oidc_client: OidcClient,
    ) -> Result<Self, Error> {
        Ok(Self {
            url,
            api_key,
            jwt_token: Arc::new(RwLock::new(None)),
            refresh_token: Arc::new(RwLock::new(None)),
            token_expiration: Arc::new(RwLock::new(None)),
            auth_provider: Arc::new(RwLock::new(AuthProvider::Oidc(oidc_client))),
            client: Client::new(),
            encryption_key: Arc::new(RwLock::new(None)),
        })
    }

    /// The schema version required by this SDK version.
    ///
    /// This must match the latest `schema_version` value set in the migration files.
    /// When adding new migrations, update this constant and set the same value
    /// in the new migration's `INSERT INTO schema_info` statement.
    pub const REQUIRED_SCHEMA_VERSION: u32 = 12;

    /// Get the full database schema SQL
    ///
    /// Returns the concatenated SQL of all migration files.
    ///
    /// Use this to set up or update the database schema by running the output
    /// through the Supabase Dashboard SQL editor or `supabase db push`.
    /// This is an **admin-only operation** — never run this from a client app.
    pub fn get_schema_sql() -> String {
        get_schema_sql_inner()
    }

    /// Check that the database schema is compatible with this SDK version
    ///
    /// This is the **recommended client-side startup check**. It queries the
    /// `schema_info` table (which is readable by all authenticated users) to
    /// verify the database has the required schema version.
    ///
    /// # Errors
    ///
    /// - [`Error::SchemaNotInitialized`] if the `schema_info` table doesn't exist
    ///   (database was never set up or is running a pre-v4 schema).
    /// - [`Error::SchemaMismatch`] if the database schema version is older than
    ///   what this SDK version requires.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Call after authentication, before using the database
    /// db.check_schema_compatibility().await?;
    /// // Database is ready for use
    /// ```
    pub async fn check_schema_compatibility(&self) -> Result<(), Error> {
        let path = "rest/v1/schema_info?key=eq.schema_version&select=value";

        let result = self.get_request(path).await;

        match result {
            Ok((status, text)) => {
                if status == StatusCode::NOT_FOUND
                    || text.contains("relation")
                    || text.contains("does not exist")
                {
                    return Err(Error::SchemaNotInitialized);
                }

                if !status.is_success() {
                    // If we get a 404-like error or permission error, schema_info
                    // table likely doesn't exist
                    return Err(Error::SchemaNotInitialized);
                }

                // Parse the response: [{"value": "4"}] or []
                let items: Vec<serde_json::Value> =
                    serde_json::from_str(&text).map_err(|_| Error::SchemaNotInitialized)?;

                if items.is_empty() {
                    return Err(Error::SchemaNotInitialized);
                }

                let version_str = items[0]
                    .get("value")
                    .and_then(|v| v.as_str())
                    .ok_or(Error::SchemaNotInitialized)?;

                let found_version: u32 = version_str
                    .parse()
                    .map_err(|_| Error::SchemaNotInitialized)?;

                if found_version < Self::REQUIRED_SCHEMA_VERSION {
                    return Err(Error::SchemaMismatch {
                        required: Self::REQUIRED_SCHEMA_VERSION,
                        found: found_version,
                    });
                }

                tracing::info!(
                    schema_version = found_version,
                    required = Self::REQUIRED_SCHEMA_VERSION,
                    "Database schema compatibility check passed"
                );

                Ok(())
            }
            Err(_) => Err(Error::SchemaNotInitialized),
        }
    }

    /// Set or update the JWT token for authentication
    pub async fn set_jwt_token(&self, token: Option<String>) {
        let mut jwt = self.jwt_token.write().await;
        *jwt = token.clone();

        let mut expiration = self.token_expiration.write().await;

        if let Some(t) = token {
            *expiration = decode_jwt_expiry(&t);
        } else {
            *expiration = None;
        }
    }

    /// Set refresh token
    pub async fn set_refresh_token(&self, token: Option<String>) {
        let mut refresh = self.refresh_token.write().await;
        *refresh = token;
    }

    /// Derives an AES-256-GCM encryption key from `password` via scrypt.
    pub async fn set_encryption_password(&self, password: &str) -> Result<(), Error> {
        let metadata = self.get_or_create_encryption_metadata().await?;
        let key = Self::derive_encryption_key(password, &metadata)?;

        let mut encryption_key = self.encryption_key.write().await;
        *encryption_key = Some(key);
        Ok(())
    }

    async fn get_or_create_encryption_metadata(&self) -> Result<EncryptionMetadataTable, Error> {
        if let Some(metadata) = self.get_encryption_metadata().await? {
            return Ok(metadata);
        }

        let metadata = EncryptionMetadataTable::new();
        let (status, text) = self
            .insert_request("rest/v1/wallet_encryption_metadata", &metadata)
            .await?;

        match status {
            s if s.is_success() => Ok(metadata),
            StatusCode::CONFLICT => self.get_encryption_metadata().await?.ok_or_else(|| {
                Error::Supabase(
                    "wallet encryption metadata conflicted but could not be loaded".to_string(),
                )
            }),
            _ => Err(Error::Supabase(format!(
                "wallet encryption metadata insert failed: HTTP {} - {}",
                status, text
            ))),
        }
    }

    async fn get_encryption_metadata(&self) -> Result<Option<EncryptionMetadataTable>, Error> {
        let path = "rest/v1/wallet_encryption_metadata?select=version,kdf,salt,scrypt_log_n,scrypt_r,scrypt_p&limit=1";
        let (status, text) = self.get_request(path).await?;

        if !status.is_success() && status != StatusCode::NO_CONTENT {
            return Err(Error::Supabase(format!(
                "wallet encryption metadata lookup failed: HTTP {} - {}",
                status, text
            )));
        }

        Ok(Self::parse_response::<EncryptionMetadataTable>(&text)?
            .and_then(|rows| rows.into_iter().next()))
    }

    fn derive_encryption_key(
        password: &str,
        metadata: &EncryptionMetadataTable,
    ) -> Result<Key<Aes256Gcm>, Error> {
        if metadata.version != ENCRYPTION_METADATA_VERSION || metadata.kdf != ENCRYPTION_KDF {
            return Err(Error::Supabase(format!(
                "unsupported wallet encryption metadata: version={}, kdf={}",
                metadata.version, metadata.kdf
            )));
        }

        let salt = hex::decode(&metadata.salt)
            .map_err(|_| Error::Supabase("invalid wallet encryption salt".to_string()))?;
        let log_n = u8::try_from(metadata.scrypt_log_n)
            .map_err(|_| Error::Supabase("invalid wallet encryption scrypt log_n".to_string()))?;
        let r = u32::try_from(metadata.scrypt_r)
            .map_err(|_| Error::Supabase("invalid wallet encryption scrypt r".to_string()))?;
        let p = u32::try_from(metadata.scrypt_p)
            .map_err(|_| Error::Supabase("invalid wallet encryption scrypt p".to_string()))?;
        let params = ScryptParams::new(log_n, r, p)
            .map_err(|_| Error::Supabase("invalid wallet encryption scrypt params".to_string()))?;
        let mut key = [0u8; ENCRYPTION_KEY_BYTES];
        scrypt::scrypt(password.as_bytes(), &salt, &params, &mut key)
            .map_err(|_| Error::Supabase("wallet encryption key derivation failed".to_string()))?;

        Ok(key.into())
    }

    async fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, DatabaseError> {
        let key_guard = self.encryption_key.read().await;
        let key = key_guard
            .as_ref()
            .ok_or(DatabaseError::Internal("Encryption key not set".into()))?;
        let cipher = Aes256Gcm::new(key);
        let nonce = Nonce::<Aes256Gcm>::generate(); // 96-bits; unique per message
        let ciphertext = cipher
            .encrypt(&nonce, data)
            .map_err(|_| DatabaseError::Internal("Encryption failed".into()))?;

        // Prepend nonce to ciphertext
        let mut result = nonce.to_vec();
        result.extend_from_slice(&ciphertext);
        Ok(result)
    }

    async fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>, DatabaseError> {
        let key_guard = self.encryption_key.read().await;
        let key = key_guard
            .as_ref()
            .ok_or(DatabaseError::Internal("Encryption key not set".into()))?;
        let cipher = Aes256Gcm::new(key);

        if data.len() < 12 {
            return Err(DatabaseError::Internal("Invalid ciphertext length".into()));
        }

        let nonce = <&Nonce<Aes256Gcm>>::try_from(&data[0..12])
            .map_err(|_| DatabaseError::Internal("Invalid nonce length".into()))?;
        let ciphertext = &data[12..];

        cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| DatabaseError::Internal("Decryption failed".into()))
    }

    async fn decrypt_proof_table(&self, p: &mut ProofTable) {
        // Decrypt secret
        if let Ok(encrypted_bytes) = hex::decode(&p.secret) {
            if let Ok(decrypted) = self.decrypt(&encrypted_bytes).await {
                if let Ok(secret_str) = String::from_utf8(decrypted) {
                    p.secret = secret_str;
                }
            }
        }

        // Decrypt C
        if let Ok(encrypted_c) = hex::decode(&p.c) {
            if let Ok(decrypted_c) = self.decrypt(&encrypted_c).await {
                p.c = hex::encode(decrypted_c);
            }
        }
    }

    /// Refresh the access token using the stored refresh token
    ///
    /// This method handles different authentication providers:
    /// - **SupabaseAuth**: Uses `POST /auth/v1/token` with `grant_type=refresh_token`
    /// - **Oidc**: Uses the OIDC provider's token endpoint
    /// - **None**: Returns an error (no provider configured)
    pub async fn refresh_access_token(&self) -> Result<(), Error> {
        let refresh_token = self.refresh_token.read().await.clone();
        let refresh = refresh_token
            .ok_or_else(|| Error::Supabase("No refresh token available".to_string()))?;

        let auth_provider = self.auth_provider.read().await.clone();

        match auth_provider {
            AuthProvider::None => {
                return Err(Error::Supabase(
                    "No authentication provider configured".to_string(),
                ));
            }
            AuthProvider::SupabaseAuth => {
                // Use Supabase GoTrue API for token refresh
                let auth_url = self
                    .url
                    .join("auth/v1/token?grant_type=refresh_token")
                    .map_err(|e| Error::Supabase(format!("Invalid auth URL: {}", e)))?;

                let body = serde_json::json!({
                    "refresh_token": refresh
                });

                let response = self
                    .client
                    .post(auth_url)
                    .header("apikey", &self.api_key)
                    .header("Content-Type", "application/json")
                    .json(&body)
                    .send()
                    .await
                    .map_err(Error::Reqwest)?;

                let status = response.status();
                if !status.is_success() {
                    let text = response.text().await.unwrap_or_default();
                    return Err(Error::Supabase(format!(
                        "Supabase token refresh failed: HTTP {} - {}",
                        status, text
                    )));
                }

                let token_response: SupabaseTokenResponse =
                    response.json().await.map_err(Error::Reqwest)?;

                self.set_jwt_token(Some(token_response.access_token)).await;

                if let Some(new_refresh) = token_response.refresh_token {
                    self.set_refresh_token(Some(new_refresh)).await;
                }

                if let Some(expires_in) = token_response.expires_in {
                    let expiration = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|e| Error::Supabase(format!("SystemTime error: {}", e)))?
                        .as_secs()
                        + expires_in as u64;
                    let mut exp = self.token_expiration.write().await;
                    *exp = Some(expiration);
                }
            }
            AuthProvider::Oidc(oidc) => {
                let client_id = oidc.client_id().ok_or_else(|| {
                    Error::Supabase("Client ID not set in OIDC client".to_string())
                })?;

                let response = oidc
                    .refresh_access_token(client_id, refresh)
                    .await
                    .map_err(|e| Error::Supabase(e.to_string()))?;

                self.set_jwt_token(Some(response.access_token)).await;

                if let Some(new_refresh) = response.refresh_token {
                    self.set_refresh_token(Some(new_refresh)).await;
                }

                if let Some(expires_in) = response.expires_in {
                    let expiration = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_err(|e| Error::Supabase(format!("SystemTime error: {}", e)))?
                        .as_secs()
                        + expires_in as u64;
                    let mut exp = self.token_expiration.write().await;
                    *exp = Some(expiration);
                }
            }
        }

        Ok(())
    }

    /// Sign up a new user and automatically set tokens if returned
    pub async fn signup(&self, email: &str, password: &str) -> Result<SupabaseAuthResponse, Error> {
        let response = SupabaseAuth::signup(&self.url, &self.api_key, email, password).await?;

        // If signup returns valid tokens (e.g. auto-confirm enabled), set them
        if !response.access_token.is_empty() {
            self.set_jwt_token(Some(response.access_token.clone()))
                .await;
        }
        if let Some(refresh) = &response.refresh_token {
            self.set_refresh_token(Some(refresh.clone())).await;
        }

        Ok(response)
    }

    /// Sign in a user and automatically set tokens on the database instance
    pub async fn signin(&self, email: &str, password: &str) -> Result<SupabaseAuthResponse, Error> {
        let response = SupabaseAuth::signin(&self.url, &self.api_key, email, password).await?;

        self.set_jwt_token(Some(response.access_token.clone()))
            .await;
        if let Some(refresh) = &response.refresh_token {
            self.set_refresh_token(Some(refresh.clone())).await;
        }
        if let Some(expires_in) = response.expires_in {
            let expiration = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| Error::Supabase(format!("SystemTime error: {}", e)))?
                .as_secs()
                + expires_in as u64;
            let mut exp = self.token_expiration.write().await;
            *exp = Some(expiration);
        }

        Ok(response)
    }

    /// Get the current JWT token if set
    pub async fn get_jwt_token(&self) -> Option<String> {
        self.jwt_token.read().await.clone()
    }

    /// Call a Supabase RPC function with JSON parameters
    pub async fn call_rpc(&self, function_name: &str, params_json: &str) -> Result<String, Error> {
        // Parse the JSON to validate it and convert to Value for sending
        // Treat empty string as empty object for convenience
        let params: serde_json::Value = if params_json.trim().is_empty() {
            serde_json::Value::Object(serde_json::Map::new())
        } else {
            serde_json::from_str(params_json).map_err(Error::Serde)?
        };

        let path = format!("rest/v1/rpc/{}", url_encode(function_name));
        let url = self.join_url(&path)?;
        let auth_bearer = self.get_auth_bearer().await;

        let res = self
            .client
            .post(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Content-Type", "application/json")
            .json(&params)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        if !status.is_success() {
            return Err(Error::Supabase(format!(
                "RPC '{}' failed: HTTP {} - {}",
                function_name, status, text
            )));
        }

        Ok(text)
    }

    /// Get the authorization token to use for requests
    ///
    /// Returns the JWT token if set, otherwise falls back to the API key.
    async fn get_auth_bearer(&self) -> String {
        // Check expiration
        let expiration = *self.token_expiration.read().await;
        if let Some(exp) = expiration {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("SystemTime should be after UNIX_EPOCH")
                .as_secs();
            // Refresh if expired or expiring in 60 seconds
            if now + 60 > exp {
                if let Err(e) = self.refresh_access_token().await {
                    tracing::warn!("Failed to refresh token: {}", e);
                }
            }
        }

        self.jwt_token
            .read()
            .await
            .clone()
            .unwrap_or_else(|| self.api_key.clone())
    }

    /// Join the base URL with a path
    pub fn join_url(&self, path: &str) -> Result<Url, DatabaseError> {
        self.url
            .join(path)
            .map_err(|e| DatabaseError::Internal(e.to_string()))
    }

    /// Make a GET request and return the response text
    async fn get_request(&self, path: &str) -> Result<(StatusCode, String), Error> {
        let url = self.join_url(path)?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "GET", url = %url, "Supabase request");

        let res = self
            .client
            .get(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "GET", url = %url, status = %status, response_len = text.len(), "Supabase response");

        Ok((status, text))
    }

    /// Make a POST request with JSON body
    async fn post_request<T: Serialize + fmt::Debug>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<(StatusCode, String), Error> {
        let url = self.join_url(path)?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "POST", url = %url, "Supabase request");

        let res = self
            .client
            .post(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Prefer", "resolution=merge-duplicates,missing=default")
            .json(body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "POST", url = %url, status = %status, response_len = text.len(), "Supabase response");

        Ok((status, text))
    }

    /// Make a plain INSERT POST request (no upsert/merge).
    ///
    /// Unlike [`post_request`], this does NOT send `Prefer: resolution=merge-duplicates`,
    /// so PostgREST returns `409 Conflict` if a row with the same primary key already
    /// exists. This is used by the optimistic-locking insert path so a concurrent
    /// row can be detected instead of silently overwritten.
    async fn insert_request<T: Serialize + fmt::Debug>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<(StatusCode, String), Error> {
        let url = self.join_url(path)?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "POST", url = %url, "Supabase insert request");

        let res = self
            .client
            .post(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Prefer", "missing=default")
            .json(body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "POST", url = %url, status = %status, response_len = text.len(), "Supabase insert response");

        Ok((status, text))
    }

    /// Make a PATCH request with JSON body
    async fn patch_request<T: Serialize + fmt::Debug>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<(StatusCode, String), Error> {
        let url = self.join_url(path)?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "PATCH", url = %url, "Supabase request");

        let res = self
            .client
            .patch(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .json(body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "PATCH", url = %url, status = %status, response_len = text.len(), "Supabase response");

        Ok((status, text))
    }

    /// Make a PATCH request and ask PostgREST to return the updated rows as JSON
    /// (`Prefer: return=representation`).  Returns `(status, body)` where body is
    /// an empty JSON array `[]` when the filter matched no rows.
    async fn patch_request_returning<T: Serialize + fmt::Debug>(
        &self,
        path: &str,
        body: &T,
    ) -> Result<(StatusCode, String), Error> {
        let url = self.join_url(path)?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "PATCH", url = %url, "Supabase request (returning)");

        let res = self
            .client
            .patch(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Prefer", "return=representation")
            .json(body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "PATCH", url = %url, status = %status, response_len = text.len(), "Supabase response (returning)");

        Ok((status, text))
    }

    /// Make a DELETE request
    async fn delete_request(&self, path: &str) -> Result<(StatusCode, String), Error> {
        let url = self.join_url(path)?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "DELETE", url = %url, "Supabase request");

        let res = self
            .client
            .delete(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "DELETE", url = %url, status = %status, response_len = text.len(), "Supabase response");

        Ok((status, text))
    }

    /// Parse a JSON response, returning None for empty responses
    fn parse_response<T: serde::de::DeserializeOwned>(text: &str) -> Result<Option<Vec<T>>, Error> {
        if text.trim().is_empty() || text.trim() == "[]" {
            return Ok(None);
        }
        let items: Vec<T> = serde_json::from_str(text).map_err(Error::Serde)?;
        if items.is_empty() {
            Ok(None)
        } else {
            Ok(Some(items))
        }
    }

    /// Parse the JSON array returned by a `Prefer: return=representation`
    /// request and return the number of affected rows.
    fn parse_returned_row_count(op_name: &str, text: &str) -> Result<usize, DatabaseError> {
        let rows: Vec<serde_json::Value> = serde_json::from_str(text).map_err(|e| {
            DatabaseError::Internal(format!(
                "{op_name} returned unexpected representation ({} bytes): {e}",
                text.len()
            ))
        })?;
        Ok(rows.len())
    }
}

#[async_trait]
impl KVStoreDatabase for SupabaseWalletDatabase {
    type Err = DatabaseError;

    async fn kv_read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, Self::Err> {
        let path = format!(
            "rest/v1/kv_store?primary_namespace=eq.{}&secondary_namespace=eq.{}&key=eq.{}",
            url_encode(primary_namespace),
            url_encode(secondary_namespace),
            url_encode(key)
        );

        let (status, text) = self.get_request(&path).await?;

        if status == StatusCode::NO_CONTENT || !status.is_success() {
            if !status.is_success() && status != StatusCode::NO_CONTENT {
                return Err(DatabaseError::Internal(format!(
                    "kv_read failed: HTTP {}",
                    status
                )));
            }
            return Ok(None);
        }

        if let Some(items) = Self::parse_response::<KVStoreTable>(&text)? {
            if let Some(item) = items.into_iter().next() {
                let bytes = hex::decode(item.value)
                    .map_err(|_| DatabaseError::Internal("Invalid hex in kv_store".into()))?;

                // Decrypt value
                let decrypted = self.decrypt(&bytes).await?;
                return Ok(Some(decrypted));
            }
        }
        Ok(None)
    }

    async fn kv_list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> Result<Vec<String>, Self::Err> {
        let path = format!(
            "rest/v1/kv_store?primary_namespace=eq.{}&secondary_namespace=eq.{}",
            url_encode(primary_namespace),
            url_encode(secondary_namespace)
        );

        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "kv_list failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<KVStoreTable>(&text)? {
            Ok(items.into_iter().map(|i| i.key).collect())
        } else {
            Ok(Vec::new())
        }
    }
}
#[async_trait]
impl Database<DatabaseError> for SupabaseWalletDatabase {
    async fn get_mint(&self, mint_url: MintUrl) -> Result<Option<MintInfo>, DatabaseError> {
        let path = format!(
            "rest/v1/mint?mint_url=eq.{}",
            url_encode(&mint_url.to_string())
        );
        let (status, text) = self.get_request(&path).await?;

        // 404 or empty result means not found
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_mint failed: HTTP {}",
                status
            )));
        }

        if let Some(mints) = Self::parse_response::<MintTable>(&text)? {
            if let Some(mint) = mints.into_iter().next() {
                return Ok(Some(mint.try_into()?));
            }
        }
        Ok(None)
    }

    async fn get_mints(&self) -> Result<HashMap<MintUrl, Option<MintInfo>>, DatabaseError> {
        let (status, text) = self.get_request("rest/v1/mint").await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_mints failed: HTTP {}",
                status
            )));
        }

        let mut map = HashMap::new();
        if let Some(mints) = Self::parse_response::<MintTable>(&text)? {
            for mint in mints {
                map.insert(
                    MintUrl::from_str(&mint.mint_url)
                        .map_err(|e| DatabaseError::Internal(e.to_string()))?,
                    Some(mint.try_into()?),
                );
            }
        }
        Ok(map)
    }

    async fn get_mint_keysets(
        &self,
        mint_url: MintUrl,
    ) -> Result<Option<Vec<KeySetInfo>>, DatabaseError> {
        let path = format!(
            "rest/v1/keyset?mint_url=eq.{}",
            url_encode(&mint_url.to_string())
        );
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_mint_keysets failed: HTTP {}",
                status
            )));
        }

        if let Some(keysets) = Self::parse_response::<KeySetTable>(&text)? {
            let result: Result<Vec<KeySetInfo>, _> =
                keysets.into_iter().map(|ks| ks.try_into()).collect();
            Ok(Some(result?))
        } else {
            Ok(None)
        }
    }

    async fn get_keyset_by_id(&self, keyset_id: &Id) -> Result<Option<KeySetInfo>, DatabaseError> {
        let path = format!(
            "rest/v1/keyset?id=eq.{}",
            url_encode(&keyset_id.to_string())
        );
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_keyset_by_id failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<KeySetTable>(&text)? {
            if let Some(item) = items.into_iter().next() {
                return Ok(Some(item.try_into()?));
            }
        }
        Ok(None)
    }

    async fn get_mint_quote(&self, quote_id: &str) -> Result<Option<MintQuote>, DatabaseError> {
        let path = format!("rest/v1/mint_quote?id=eq.{}", url_encode(quote_id));
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_mint_quote failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<MintQuoteTable>(&text)? {
            if let Some(item) = items.into_iter().next() {
                return Ok(Some(item.try_into()?));
            }
        }
        Ok(None)
    }

    async fn get_mint_quotes(&self) -> Result<Vec<MintQuote>, DatabaseError> {
        let (status, text) = self.get_request("rest/v1/mint_quote").await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_mint_quotes failed: HTTP {}",
                status
            )));
        }

        if let Some(quotes) = Self::parse_response::<MintQuoteTable>(&text)? {
            quotes.into_iter().map(|q| q.try_into()).collect()
        } else {
            Ok(Vec::new())
        }
    }

    async fn get_unissued_mint_quotes(&self) -> Result<Vec<MintQuote>, DatabaseError> {
        let (status, text) = self
            // PostgREST can't compare two columns, so `amount_paid.gt.0` fetches
            // a superset and partially issued quotes are picked out below.
            .get_request(
                "rest/v1/mint_quote?or=(amount_issued.eq.0,amount_paid.gt.0,payment_method.neq.bolt11)",
            )
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_unissued_mint_quotes failed: HTTP {}",
                status
            )));
        }

        if let Some(quotes) = Self::parse_response::<MintQuoteTable>(&text)? {
            quotes
                .into_iter()
                .filter(|q| {
                    q.amount_issued == 0
                        || q.amount_paid > q.amount_issued
                        || q.payment_method != "bolt11"
                })
                .map(|q| q.try_into())
                .collect()
        } else {
            Ok(Vec::new())
        }
    }

    async fn get_melt_quote(
        &self,
        quote_id: &str,
    ) -> Result<Option<wallet::MeltQuote>, DatabaseError> {
        let path = format!("rest/v1/melt_quote?id=eq.{}", url_encode(quote_id));
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_melt_quote failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<MeltQuoteTable>(&text)? {
            if let Some(item) = items.into_iter().next() {
                return Ok(Some(item.try_into()?));
            }
        }
        Ok(None)
    }

    async fn get_melt_quotes(&self) -> Result<Vec<wallet::MeltQuote>, DatabaseError> {
        let (status, text) = self.get_request("rest/v1/melt_quote").await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_melt_quotes failed: HTTP {}",
                status
            )));
        }

        if let Some(quotes) = Self::parse_response::<MeltQuoteTable>(&text)? {
            quotes.into_iter().map(|q| q.try_into()).collect()
        } else {
            Ok(Vec::new())
        }
    }

    async fn get_keys(&self, id: &Id) -> Result<Option<Keys>, DatabaseError> {
        let path = format!("rest/v1/key?id=eq.{}", url_encode(&id.to_string()));
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_keys failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<KeyTable>(&text)? {
            if let Some(item) = items.into_iter().next() {
                return Ok(Some(item.try_into()?));
            }
        }
        Ok(None)
    }

    async fn get_proofs(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        spending_conditions: Option<Vec<SpendingConditions>>,
    ) -> Result<Vec<ProofInfo>, DatabaseError> {
        // Empty `Some(vec![])` state filter matches no proof (see ProofInfo::matches_conditions).
        if state.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }

        let mut query = "rest/v1/proof?select=*".to_owned();
        if let Some(ref url) = mint_url {
            query.push_str(&format!("&mint_url=eq.{}", url_encode(&url.to_string())));
        }
        if let Some(ref u) = unit {
            query.push_str(&format!("&unit=eq.{}", url_encode(&u.to_string())));
        }
        if let Some(ref states) = state {
            let s_str: Vec<String> = states.iter().map(|s| s.to_string()).collect();
            query.push_str(&format!("&state=in.({})", s_str.join(",")));
        }

        let (status, text) = self.get_request(&query).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_proofs failed: HTTP {}",
                status
            )));
        }

        let mut result = Vec::new();
        if let Some(proofs) = Self::parse_response::<ProofTable>(&text)? {
            for mut p in proofs {
                self.decrypt_proof_table(&mut p).await;

                let info: ProofInfo = p.try_into()?;
                if info.matches_conditions(&mint_url, &unit, &state, &spending_conditions) {
                    result.push(info);
                }
            }
        }

        Ok(result)
    }

    async fn get_proofs_by_ys(&self, ys: Vec<PublicKey>) -> Result<Vec<ProofInfo>, DatabaseError> {
        if ys.is_empty() {
            return Ok(Vec::new());
        }

        let ys_str: Vec<String> = ys.iter().map(|y| hex::encode(y.to_bytes())).collect();
        let filter = format!("({})", ys_str.join(","));
        let path = format!("rest/v1/proof?y=in.{}", filter);

        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_proofs_by_ys failed: HTTP {}",
                status
            )));
        }

        if let Some(proofs) = Self::parse_response::<ProofTable>(&text)? {
            let mut result = Vec::new();
            for mut p in proofs {
                self.decrypt_proof_table(&mut p).await;

                result.push(p.try_into()?);
            }
            Ok(result)
        } else {
            Ok(Vec::new())
        }
    }

    async fn get_balance(
        &self,
        mint_url: Option<MintUrl>,
        unit: Option<CurrencyUnit>,
        state: Option<Vec<State>>,
        keyset_filter: Option<BalanceKeysetFilter>,
    ) -> Result<u64, DatabaseError> {
        cdk_common::database::wallet::get_balance_from_proofs(
            self,
            mint_url,
            unit,
            state,
            keyset_filter,
        )
        .await
    }

    async fn get_transaction(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, DatabaseError> {
        let id_hex = transaction_id.to_string();
        let path = format!("rest/v1/transactions?id=eq.{}", url_encode(&id_hex));

        let (status, text) = self.get_request(&path).await?;

        // 404 or empty result means not found
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_transaction failed: HTTP {}",
                status
            )));
        }

        if let Some(txs) = Self::parse_response::<TransactionTable>(&text)? {
            if let Some(t) = txs.into_iter().next() {
                return Ok(Some(t.try_into()?));
            }
        }
        Ok(None)
    }

    async fn list_transactions(
        &self,
        mint_url: Option<MintUrl>,
        direction: Option<TransactionDirection>,
        unit: Option<CurrencyUnit>,
    ) -> Result<Vec<Transaction>, DatabaseError> {
        let mut query = String::from("rest/v1/transactions?select=*");
        if let Some(url) = mint_url {
            query.push_str(&format!("&mint_url=eq.{}", url_encode(&url.to_string())));
        }
        if let Some(d) = direction {
            query.push_str(&format!("&direction=eq.{}", url_encode(&d.to_string())));
        }
        if let Some(u) = unit {
            query.push_str(&format!("&unit=eq.{}", url_encode(&u.to_string())));
        }

        let (status, text) = self.get_request(&query).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "list_transactions failed: HTTP {}",
                status
            )));
        }

        if let Some(txs) = Self::parse_response::<TransactionTable>(&text)? {
            txs.into_iter().map(|t| t.try_into()).collect()
        } else {
            Ok(Vec::new())
        }
    }

    async fn update_proofs(
        &self,
        added: Vec<ProofInfo>,
        removed_ys: Vec<PublicKey>,
    ) -> Result<(), DatabaseError> {
        // If nothing to do, return early
        if added.is_empty() && removed_ys.is_empty() {
            return Ok(());
        }

        // PostgreSQL rejects a multi-row upsert that hits the same `y` twice.
        let deduped_added = dedupe_proofs_for_upsert(added);

        // Convert proofs to table format for the RPC call
        let mut proofs_json: Vec<serde_json::Value> = Vec::with_capacity(deduped_added.len());
        for p in deduped_added {
            let mut table: ProofTable = p.try_into()?;

            // Encrypt secret
            let secret_bytes = table.secret.as_bytes();
            let encrypted = self.encrypt(secret_bytes).await?;
            table.secret = hex::encode(encrypted);

            // Encrypt C
            if let Ok(c_bytes) = hex::decode(&table.c) {
                let encrypted_c = self.encrypt(&c_bytes).await?;
                table.c = hex::encode(encrypted_c);
            }

            proofs_json.push(serde_json::to_value(&table).map_err(DatabaseError::from)?);
        }

        // Convert Y values to hex strings
        let ys_json: Vec<String> = removed_ys
            .iter()
            .map(|y| hex::encode(y.to_bytes()))
            .collect();

        // Try atomic RPC first
        let rpc_body = serde_json::json!({
            "p_proofs_to_add": proofs_json,
            "p_ys_to_remove": ys_json
        });

        let url = self.join_url("rest/v1/rpc/update_proofs_atomic")?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(
            method = "POST",
            url = %url,
            proofs_count = proofs_json.len(),
            remove_count = ys_json.len(),
            "Supabase atomic update_proofs RPC"
        );

        let res = self
            .client
            .post(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Content-Type", "application/json")
            .json(&rpc_body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(
            method = "POST",
            url = %url,
            status = %status,
            response_len = text.len(),
            "Supabase atomic update_proofs response"
        );

        if status.is_success() {
            return Ok(());
        }

        Err(DatabaseError::Internal(format!(
            "update_proofs_atomic RPC failed: HTTP {}. Ensure migrations have been run.",
            status
        )))
    }

    async fn update_proofs_state(
        &self,
        ys: Vec<PublicKey>,
        state: State,
    ) -> Result<(), DatabaseError> {
        if ys.is_empty() {
            return Ok(());
        }

        let ys_str: Vec<String> = ys.iter().map(|y| hex::encode(y.to_bytes())).collect();
        let filter = format!("({})", ys_str.join(","));
        let path = format!("rest/v1/proof?y=in.{}", filter);

        let (status, response_text) = self
            .patch_request(&path, &serde_json::json!({ "state": state.to_string() }))
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_proofs_state failed: HTTP {} - {}",
                status, response_text
            )));
        }

        Ok(())
    }

    async fn add_transaction(&self, transaction: Transaction) -> Result<(), DatabaseError> {
        let item: TransactionTable = transaction.try_into()?;
        let (status, response_text) = self
            .post_request("rest/v1/transactions?on_conflict=id,wallet_id", &item)
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_transaction failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn remove_transaction(&self, transaction_id: TransactionId) -> Result<(), DatabaseError> {
        let id_hex = transaction_id.to_string();
        let path = format!("rest/v1/transactions?id=eq.{}", url_encode(&id_hex));

        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "remove_transaction failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn update_mint_url(
        &self,
        old_mint_url: MintUrl,
        new_mint_url: MintUrl,
    ) -> Result<(), DatabaseError> {
        let old_encoded = url_encode(&old_mint_url.to_string());
        let update_body = serde_json::json!({ "mint_url": new_mint_url.to_string() });

        // Update mint table first (parent table)
        let path = format!("rest/v1/mint?mint_url=eq.{}", old_encoded);
        let (status, response_text) = self.patch_request(&path, &update_body).await?;
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_mint_url (mint) failed: HTTP {} - {}",
                status, response_text
            )));
        }

        // Update keyset table
        let path = format!("rest/v1/keyset?mint_url=eq.{}", old_encoded);
        let (status, response_text) = self.patch_request(&path, &update_body).await?;
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_mint_url (keyset) failed: HTTP {} - {}",
                status, response_text
            )));
        }

        // Update mint_quote table
        let path = format!("rest/v1/mint_quote?mint_url=eq.{}", old_encoded);
        let (status, response_text) = self.patch_request(&path, &update_body).await?;
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_mint_url (mint_quote) failed: HTTP {} - {}",
                status, response_text
            )));
        }

        // Update proof table
        let path = format!("rest/v1/proof?mint_url=eq.{}", old_encoded);
        let (status, response_text) = self.patch_request(&path, &update_body).await?;
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_mint_url (proof) failed: HTTP {} - {}",
                status, response_text
            )));
        }

        // Update transactions table
        let path = format!("rest/v1/transactions?mint_url=eq.{}", old_encoded);
        let (status, response_text) = self.patch_request(&path, &update_body).await?;
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_mint_url (transactions) failed: HTTP {} - {}",
                status, response_text
            )));
        }

        Ok(())
    }

    async fn increment_keyset_counter(
        &self,
        keyset_id: &Id,
        count: u32,
    ) -> Result<u32, DatabaseError> {
        // Use Supabase RPC for atomic increment
        // This calls the increment_keyset_counter PostgreSQL function
        let rpc_body = serde_json::json!({
            "p_keyset_id": keyset_id.to_string(),
            "p_increment": count
        });

        let url = self.join_url("rest/v1/rpc/increment_keyset_counter")?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "POST", url = %url, keyset_id = %keyset_id, increment = count, "Supabase RPC request");

        let res = self
            .client
            .post(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Content-Type", "application/json")
            .header("Prefer", "return=representation")
            .json(&rpc_body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "POST", url = %url, status = %status, response_len = text.len(), "Supabase RPC response");

        if status.is_success() {
            // RPC returns the new counter value directly
            let new_counter: i64 = serde_json::from_str(&text).map_err(|e| {
                DatabaseError::Internal(format!("Failed to parse counter response: {}", e))
            })?;
            return u32::try_from(new_counter).map_err(|_| DatabaseError::AmountOverflow);
        }

        if serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("code")
                    .and_then(|code| code.as_str())
                    .map(str::to_owned)
            })
            .as_deref()
            == Some("22003")
        {
            return Err(DatabaseError::AmountOverflow);
        }

        Err(DatabaseError::Internal(format!(
            "increment_keyset_counter RPC failed: HTTP {}. Ensure migrations have been run.",
            status
        )))
    }

    async fn advance_keyset_counter(
        &self,
        keyset_id: &Id,
        minimum_counter: u32,
    ) -> Result<u32, DatabaseError> {
        let rpc_body = serde_json::json!({
            "p_keyset_id": keyset_id.to_string(),
            "p_minimum_counter": minimum_counter
        });

        let url = self.join_url("rest/v1/rpc/advance_keyset_counter")?;
        let auth_bearer = self.get_auth_bearer().await;

        tracing::debug!(method = "POST", url = %url, keyset_id = %keyset_id, minimum_counter = minimum_counter, "Supabase RPC request");

        let res = self
            .client
            .post(url.clone())
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Content-Type", "application/json")
            .header("Prefer", "return=representation")
            .json(&rpc_body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        tracing::debug!(method = "POST", url = %url, status = %status, response_len = text.len(), "Supabase RPC response");

        if status.is_success() {
            let new_counter: i64 = serde_json::from_str(&text).map_err(|e| {
                DatabaseError::Internal(format!("Failed to parse counter response: {}", e))
            })?;
            return u32::try_from(new_counter).map_err(|_| DatabaseError::AmountOverflow);
        }

        if serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("code")
                    .and_then(|code| code.as_str())
                    .map(str::to_owned)
            })
            .as_deref()
            == Some("22003")
        {
            return Err(DatabaseError::AmountOverflow);
        }

        Err(DatabaseError::Internal(format!(
            "advance_keyset_counter RPC failed: HTTP {}. Ensure migrations have been run.",
            status
        )))
    }

    async fn increment_derivation_counter(
        &self,
        namespace: &str,
        count: u32,
    ) -> Result<u32, DatabaseError> {
        let rpc_body = serde_json::json!({
            "p_namespace": namespace,
            "p_increment": count
        });
        let url = self.join_url("rest/v1/rpc/increment_derivation_counter")?;
        let auth_bearer = self.get_auth_bearer().await;

        let res = self
            .client
            .post(url)
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Content-Type", "application/json")
            .header("Prefer", "return=representation")
            .json(&rpc_body)
            .send()
            .await
            .map_err(Error::Reqwest)?;
        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        if status.is_success() {
            let new_counter: i64 = serde_json::from_str(&text).map_err(|err| {
                DatabaseError::Internal(format!(
                    "Failed to parse derivation counter response: {}",
                    err
                ))
            })?;
            return u32::try_from(new_counter).map_err(|_| DatabaseError::AmountOverflow);
        }

        Err(DatabaseError::Internal(format!(
            "increment_derivation_counter RPC failed: HTTP {}. Ensure migrations have been run.",
            status
        )))
    }

    async fn reserve_derivation_index(
        &self,
        namespace: &str,
        minimum_index: u32,
    ) -> Result<u32, DatabaseError> {
        minimum_index
            .checked_add(1)
            .ok_or(DatabaseError::AmountOverflow)?;
        let rpc_body = serde_json::json!({
            "p_namespace": namespace,
            "p_minimum_index": minimum_index
        });
        let url = self.join_url("rest/v1/rpc/reserve_derivation_index")?;
        let auth_bearer = self.get_auth_bearer().await;

        let res = self
            .client
            .post(url)
            .header("apikey", &self.api_key)
            .header("Authorization", format!("Bearer {}", auth_bearer))
            .header("Content-Type", "application/json")
            .header("Prefer", "return=representation")
            .json(&rpc_body)
            .send()
            .await
            .map_err(Error::Reqwest)?;
        let status = res.status();
        let text = res.text().await.map_err(Error::Reqwest)?;

        if status.is_success() {
            let new_counter: i64 = serde_json::from_str(&text).map_err(|err| {
                DatabaseError::Internal(format!(
                    "Failed to parse derivation counter response: {}",
                    err
                ))
            })?;
            return u32::try_from(new_counter).map_err(|_| DatabaseError::AmountOverflow);
        }

        if serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| {
                value
                    .get("code")
                    .and_then(|code| code.as_str())
                    .map(str::to_owned)
            })
            .as_deref()
            == Some("22003")
        {
            return Err(DatabaseError::AmountOverflow);
        }
        Err(DatabaseError::Internal(format!(
            "reserve_derivation_index RPC failed: HTTP {}. Ensure migrations have been run.",
            status
        )))
    }

    async fn add_mint(
        &self,
        mint_url: MintUrl,
        mint_info: Option<MintInfo>,
    ) -> Result<(), DatabaseError> {
        let info_table: MintTable = match mint_info {
            Some(info) => MintTable::from_info(mint_url.clone(), info)?,
            None => MintTable {
                mint_url: mint_url.to_string(),
                ..Default::default()
            },
        };

        let (status, response_text) = self
            .post_request("rest/v1/mint?on_conflict=mint_url,wallet_id", &info_table)
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_mint failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn remove_mint(&self, mint_url: MintUrl) -> Result<(), DatabaseError> {
        let path = format!(
            "rest/v1/mint?mint_url=eq.{}",
            url_encode(&mint_url.to_string())
        );
        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "remove_mint failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn add_mint_keysets(
        &self,
        mint_url: MintUrl,
        keysets: Vec<KeySetInfo>,
    ) -> Result<(), DatabaseError> {
        if keysets.is_empty() {
            return Ok(());
        }

        let items: Result<Vec<KeySetTable>, DatabaseError> = keysets
            .into_iter()
            .map(|k| KeySetTable::from_info(mint_url.clone(), k))
            .collect();
        let items = items?;

        let (status, response_text) = self
            .post_request("rest/v1/keyset?on_conflict=id,wallet_id", &items)
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_mint_keysets failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn add_mint_quote(&self, quote: MintQuote) -> Result<(), DatabaseError> {
        let expected_version = quote.version;
        let item: MintQuoteTable = quote.try_into()?;
        // Try UPDATE first with an update projection that omits
        // `used_by_operation`, so existing reservations are preserved and
        // only reserve/release can change ownership.
        let update = item.as_update(expected_version.wrapping_add(1));

        let path = format!(
            "rest/v1/mint_quote?id=eq.{}&version=eq.{}&select=id",
            url_encode(&item.id),
            expected_version
        );

        // Use `return=representation` so PostgREST returns the updated rows as JSON.
        // An empty array `[]` means the version filter matched nothing — the row either
        // doesn't exist yet or was concurrently modified.
        let (status, response_text) = self.patch_request_returning(&path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_mint_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }

        let row_count = Self::parse_returned_row_count("add_mint_quote", &response_text)?;

        if row_count > 0 {
            // PATCH updated an existing row — done.
            return Ok(());
        }

        // No rows updated: either the row doesn't exist yet (INSERT), or it exists
        // with a different version (concurrent update). Attempt a plain INSERT that
        // stores the quote's own version and `used_by_operation`, and fails with
        // 409 on a primary-key conflict.
        let (status, response_text) = self.insert_request("rest/v1/mint_quote", &item).await?;

        if status.is_success() {
            return Ok(());
        }

        if status == StatusCode::CONFLICT {
            // Row already exists but the version filter above did not match it.
            return Err(DatabaseError::ConcurrentUpdate);
        }

        Err(DatabaseError::Internal(format!(
            "add_mint_quote insert failed: HTTP {} - {}",
            status, response_text
        )))
    }

    async fn remove_mint_quote(&self, quote_id: &str) -> Result<(), DatabaseError> {
        let path = format!("rest/v1/mint_quote?id=eq.{}", url_encode(quote_id));
        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "remove_mint_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn add_melt_quote(&self, quote: wallet::MeltQuote) -> Result<(), DatabaseError> {
        let expected_version = quote.version;
        let item: MeltQuoteTable = quote.try_into()?;
        // Try UPDATE first with an update projection that omits
        // `used_by_operation`, so existing reservations are preserved and
        // only reserve/release can change ownership.
        let update = item.as_update(expected_version.wrapping_add(1));

        let path = format!(
            "rest/v1/melt_quote?id=eq.{}&version=eq.{}&select=id",
            url_encode(&item.id),
            expected_version
        );

        // Use `return=representation` so PostgREST returns the updated rows as JSON.
        // An empty array `[]` means the version filter matched nothing — the row either
        // doesn't exist yet or was concurrently modified.
        let (status, response_text) = self.patch_request_returning(&path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_melt_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }

        let row_count = Self::parse_returned_row_count("add_melt_quote", &response_text)?;

        if row_count > 0 {
            // PATCH updated an existing row — done.
            return Ok(());
        }

        // No rows updated: either the row doesn't exist yet (INSERT), or it exists
        // with a different version (concurrent update). Attempt a plain INSERT that
        // stores the quote's own version and `used_by_operation`, and fails with
        // 409 on a primary-key conflict.
        let (status, response_text) = self.insert_request("rest/v1/melt_quote", &item).await?;

        if status.is_success() {
            return Ok(());
        }

        if status == StatusCode::CONFLICT {
            // Row already exists but the version filter above did not match it.
            return Err(DatabaseError::ConcurrentUpdate);
        }

        Err(DatabaseError::Internal(format!(
            "add_melt_quote insert failed: HTTP {} - {}",
            status, response_text
        )))
    }

    async fn remove_melt_quote(&self, quote_id: &str) -> Result<(), DatabaseError> {
        let path = format!("rest/v1/melt_quote?id=eq.{}", url_encode(quote_id));
        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "remove_melt_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn add_keys(&self, keyset: KeySet) -> Result<(), DatabaseError> {
        keyset.verify_id().map_err(DatabaseError::from)?;
        let item = KeyTable::from_keyset(&keyset)?;

        let (status, response_text) = self
            .post_request("rest/v1/key?on_conflict=id,wallet_id", &item)
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_keys failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn remove_keys(&self, id: &Id) -> Result<(), DatabaseError> {
        let path = format!("rest/v1/key?id=eq.{}", url_encode(&id.to_string()));
        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "remove_keys failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn kv_write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), DatabaseError> {
        // Encrypt value
        let encrypted = self.encrypt(value).await?;

        let item = KVStoreTable {
            primary_namespace: primary_namespace.to_string(),
            secondary_namespace: secondary_namespace.to_string(),
            key: key.to_string(),
            value: hex::encode(encrypted),
            _extra: Default::default(),
        };

        let (status, response_text) = self
            .post_request(
                "rest/v1/kv_store?on_conflict=primary_namespace,secondary_namespace,key,wallet_id",
                &item,
            )
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "kv_write failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn kv_remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<(), DatabaseError> {
        let path = format!(
            "rest/v1/kv_store?primary_namespace=eq.{}&secondary_namespace=eq.{}&key=eq.{}",
            url_encode(primary_namespace),
            url_encode(secondary_namespace),
            url_encode(key)
        );
        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "kv_remove failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn kv_read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, DatabaseError> {
        // Delegate to the KVStoreDatabase impl
        KVStoreDatabase::kv_read(self, primary_namespace, secondary_namespace, key).await
    }

    async fn kv_list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> Result<Vec<String>, DatabaseError> {
        // Delegate to the KVStoreDatabase impl
        KVStoreDatabase::kv_list(self, primary_namespace, secondary_namespace).await
    }

    // ========== Saga methods ==========

    async fn add_saga(&self, saga: WalletSaga) -> Result<(), DatabaseError> {
        let saga_json = serde_json::to_string(&saga)
            .map_err(|e| DatabaseError::Internal(format!("Serialize saga: {e}")))?;

        let item = SagaTable {
            id: saga.id.to_string(),
            data: saga_json,
            version: saga.version as i32,
            completed: false,
            created_at: saga.created_at as i64,
            updated_at: saga.updated_at as i64,
            _extra: Default::default(),
        };

        let (status, response_text) = self
            .post_request("rest/v1/saga?on_conflict=id,wallet_id", &item)
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_saga failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn get_saga(&self, id: &uuid::Uuid) -> Result<Option<WalletSaga>, DatabaseError> {
        let path = format!("rest/v1/saga?id=eq.{}", url_encode(&id.to_string()));
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_saga failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<SagaTable>(&text)? {
            if let Some(item) = items.into_iter().next() {
                let saga: WalletSaga = serde_json::from_str(&item.data)
                    .map_err(|e| DatabaseError::Internal(format!("Deserialize saga: {e}")))?;
                return Ok(Some(saga));
            }
        }
        Ok(None)
    }

    async fn update_saga(&self, saga: WalletSaga) -> Result<bool, DatabaseError> {
        let expected_version = saga.version.saturating_sub(1);
        let saga_json = serde_json::to_string(&saga)
            .map_err(|e| DatabaseError::Internal(format!("Serialize saga: {e}")))?;

        let item = SagaTable {
            id: saga.id.to_string(),
            data: saga_json,
            version: saga.version as i32,
            completed: false,
            created_at: saga.created_at as i64,
            updated_at: saga.updated_at as i64,
            _extra: Default::default(),
        };

        // Use PostgREST filtering to only update if version matches (optimistic locking)
        let path = format!(
            "rest/v1/saga?id=eq.{}&version=eq.{}",
            url_encode(&saga.id.to_string()),
            expected_version
        );

        // Use `return=representation` so PostgREST reports which rows were actually
        // updated. An empty array means the version filter matched no row (stale
        // update / concurrent modification), so the update did not succeed.
        let (status, response_text) = self.patch_request_returning(&path, &item).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "update_saga failed: HTTP {} - {}",
                status, response_text
            )));
        }

        let updated: serde_json::Value =
            serde_json::from_str(&response_text).unwrap_or(serde_json::Value::Null);
        let row_count = updated.as_array().map(|a| a.len()).unwrap_or(0);

        Ok(row_count > 0)
    }

    async fn delete_saga(&self, id: &uuid::Uuid) -> Result<(), DatabaseError> {
        let path = format!("rest/v1/saga?id=eq.{}", url_encode(&id.to_string()));
        let (status, response_text) = self.delete_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "delete_saga failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn get_incomplete_sagas(&self) -> Result<Vec<WalletSaga>, DatabaseError> {
        let path = "rest/v1/saga?completed=eq.false&order=created_at.asc";
        let (status, text) = self.get_request(path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_incomplete_sagas failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<SagaTable>(&text)? {
            let mut sagas = Vec::new();
            for item in items {
                let saga: WalletSaga = serde_json::from_str(&item.data)
                    .map_err(|e| DatabaseError::Internal(format!("Deserialize saga: {e}")))?;
                sagas.push(saga);
            }
            Ok(sagas)
        } else {
            Ok(Vec::new())
        }
    }

    // ========== Proof reservation methods ==========

    async fn reserve_proofs(
        &self,
        ys: Vec<PublicKey>,
        operation_id: &uuid::Uuid,
    ) -> Result<(), DatabaseError> {
        if ys.is_empty() {
            return Ok(());
        }

        let op_id_str = operation_id.to_string();
        let update = serde_json::json!({
            "state": State::Reserved.to_string(),
            "used_by_operation": op_id_str,
        });

        // Filtering on state=Unspent keeps two operations from reserving the
        // same proof, and a single PATCH keeps the whole set in one statement.
        let y_list: Vec<String> = ys.iter().map(|y| hex::encode(y.to_bytes())).collect();
        let patch_path = format!(
            "rest/v1/proof?y=in.({})&state=eq.{}",
            y_list.join(","),
            url_encode(&State::Unspent.to_string())
        );

        let (status, response_text) = self.patch_request(&patch_path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "reserve_proofs: update failed: HTTP {} - {}",
                status, response_text
            )));
        }

        // PostgREST returns 204 No Content whether or not any row matched, so
        // read back what was reserved. If some proof was not unspent, undo the
        // partial reservation rather than leaving it behind.
        let reserved_proofs = self.get_reserved_proofs(operation_id).await?;
        if !ys.iter().all(|y| reserved_proofs.iter().any(|p| p.y == *y)) {
            self.release_proofs(operation_id).await?;
            return Err(DatabaseError::ProofNotUnspent);
        }

        Ok(())
    }

    async fn release_proofs(&self, operation_id: &uuid::Uuid) -> Result<(), DatabaseError> {
        let op_id_str = operation_id.to_string();

        // Release only live reservations owned by this operation. In
        // particular, never resurrect a proof already finalized as Spent.
        let update = serde_json::json!({
            "state": State::Unspent.to_string(),
            "used_by_operation": null,
        });
        let path = format!(
            "rest/v1/proof?used_by_operation=eq.{}&state=in.({},{})",
            url_encode(&op_id_str),
            url_encode(&State::Reserved.to_string()),
            url_encode(&State::Pending.to_string())
        );
        let (status, response_text) = self.patch_request(&path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "release_proofs failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn get_reserved_proofs(
        &self,
        operation_id: &uuid::Uuid,
    ) -> Result<Vec<ProofInfo>, DatabaseError> {
        let op_id_str = operation_id.to_string();
        let path = format!(
            "rest/v1/proof?used_by_operation=eq.{}",
            url_encode(&op_id_str)
        );
        let (status, text) = self.get_request(&path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_reserved_proofs failed: HTTP {}",
                status
            )));
        }

        if let Some(items) = Self::parse_response::<ProofTable>(&text)? {
            let mut proofs = Vec::with_capacity(items.len());
            for mut p in items {
                self.decrypt_proof_table(&mut p).await;
                proofs.push(p.try_into()?);
            }
            Ok(proofs)
        } else {
            Ok(Vec::new())
        }
    }

    // ========== Quote reservation methods ==========

    async fn reserve_melt_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), DatabaseError> {
        let op_id_str = operation_id.to_string();

        let update = serde_json::json!({
            "used_by_operation": op_id_str,
        });

        // Use PostgREST filters on PATCH for atomic reservation.
        // We filter for both the quote ID and ensuring it is currently not reserved (used_by_operation IS NULL).
        let patch_path = format!(
            "rest/v1/melt_quote?id=eq.{}&used_by_operation=is.null&select=id",
            url_encode(quote_id)
        );

        let (status, response_text) = self.patch_request_returning(&patch_path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "reserve_melt_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }

        if Self::parse_returned_row_count("reserve_melt_quote", &response_text)? > 0 {
            return Ok(());
        }

        match self.get_melt_quote(quote_id).await? {
            Some(_) => Err(DatabaseError::QuoteAlreadyInUse),
            None => Err(DatabaseError::UnknownQuote),
        }
    }

    async fn release_melt_quote(&self, operation_id: &uuid::Uuid) -> Result<(), DatabaseError> {
        let op_id_str = operation_id.to_string();

        let update = serde_json::json!({
            "used_by_operation": null,
        });
        let path = format!(
            "rest/v1/melt_quote?used_by_operation=eq.{}",
            url_encode(&op_id_str)
        );
        let (status, response_text) = self.patch_request(&path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "release_melt_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn reserve_mint_quote(
        &self,
        quote_id: &str,
        operation_id: &uuid::Uuid,
    ) -> Result<(), DatabaseError> {
        let op_id_str = operation_id.to_string();

        let update = serde_json::json!({
            "used_by_operation": op_id_str,
        });

        // Use PostgREST filters on PATCH for atomic reservation.
        // We filter for both the quote ID and ensuring it is currently not reserved (used_by_operation IS NULL).
        let patch_path = format!(
            "rest/v1/mint_quote?id=eq.{}&used_by_operation=is.null&select=id",
            url_encode(quote_id)
        );

        let (status, response_text) = self.patch_request_returning(&patch_path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "reserve_mint_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }

        if Self::parse_returned_row_count("reserve_mint_quote", &response_text)? > 0 {
            return Ok(());
        }

        match self.get_mint_quote(quote_id).await? {
            Some(_) => Err(DatabaseError::QuoteAlreadyInUse),
            None => Err(DatabaseError::UnknownQuote),
        }
    }

    async fn release_mint_quote(&self, operation_id: &uuid::Uuid) -> Result<(), DatabaseError> {
        let op_id_str = operation_id.to_string();

        let update = serde_json::json!({
            "used_by_operation": null,
        });
        let path = format!(
            "rest/v1/mint_quote?used_by_operation=eq.{}",
            url_encode(&op_id_str)
        );
        let (status, response_text) = self.patch_request(&path, &update).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "release_mint_quote failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn add_p2pk_key(
        &self,
        pubkey: &PublicKey,
        derivation_path: DerivationPath,
        derivation_index: u32,
    ) -> Result<(), DatabaseError> {
        let created_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| DatabaseError::Internal(format!("SystemTime error: {}", e)))?
            .as_secs();

        let item = P2PKSigningKeyTable {
            pubkey: hex::encode(pubkey.to_bytes()),
            derivation_index: derivation_index as i64,
            derivation_path: derivation_path.to_string(),
            created_time: created_time as i64,
            _extra: Default::default(),
        };

        let (status, response_text) = self
            .post_request(
                "rest/v1/p2pk_signing_key?on_conflict=pubkey,wallet_id",
                &item,
            )
            .await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "add_p2pk_key failed: HTTP {} - {}",
                status, response_text
            )));
        }
        Ok(())
    }

    async fn get_p2pk_key(
        &self,
        pubkey: &PublicKey,
    ) -> Result<Option<wallet::P2PKSigningKey>, DatabaseError> {
        let path = format!(
            "rest/v1/p2pk_signing_key?pubkey=eq.{}",
            url_encode(&hex::encode(pubkey.to_bytes()))
        );
        let (status, text) = self.get_request(&path).await?;

        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "get_p2pk_key failed: HTTP {}",
                status
            )));
        }

        if let Some(rows) = Self::parse_response::<P2PKSigningKeyTable>(&text)? {
            if let Some(row) = rows.into_iter().next() {
                return Ok(Some(row.try_into()?));
            }
        }
        Ok(None)
    }

    async fn list_p2pk_keys(&self) -> Result<Vec<wallet::P2PKSigningKey>, DatabaseError> {
        let path = "rest/v1/p2pk_signing_key?order=derivation_index.desc";
        let (status, text) = self.get_request(path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "list_p2pk_keys failed: HTTP {}",
                status
            )));
        }

        if let Some(rows) = Self::parse_response::<P2PKSigningKeyTable>(&text)? {
            rows.into_iter()
                .map(|row| row.try_into())
                .collect::<Result<Vec<_>, _>>()
        } else {
            Ok(Vec::new())
        }
    }

    async fn latest_p2pk(&self) -> Result<Option<wallet::P2PKSigningKey>, DatabaseError> {
        let path = "rest/v1/p2pk_signing_key?order=derivation_index.desc&limit=1";
        let (status, text) = self.get_request(path).await?;

        if !status.is_success() {
            return Err(DatabaseError::Internal(format!(
                "latest_p2pk failed: HTTP {}",
                status
            )));
        }

        if let Some(rows) = Self::parse_response::<P2PKSigningKeyTable>(&text)? {
            if let Some(row) = rows.into_iter().next() {
                return Ok(Some(row.try_into()?));
            }
        }
        Ok(None)
    }
}

// Data Structures for Supabase Tables (Serde)

// Note: All table structs use `deny_unknown_fields = false` (serde default) to allow
// extra columns added by other applications (e.g., user_id, opt_version) without breaking.

#[derive(Debug, Serialize, Deserialize)]
struct EncryptionMetadataTable {
    version: i64,
    kdf: String,
    salt: String,
    scrypt_log_n: i64,
    scrypt_r: i64,
    scrypt_p: i64,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl EncryptionMetadataTable {
    fn new() -> Self {
        let mut salt = [0u8; ENCRYPTION_SALT_BYTES];
        OsRng.fill_bytes(&mut salt);

        Self {
            version: ENCRYPTION_METADATA_VERSION,
            kdf: ENCRYPTION_KDF.to_string(),
            salt: hex::encode(salt),
            scrypt_log_n: SCRYPT_LOG_N as i64,
            scrypt_r: SCRYPT_R as i64,
            scrypt_p: SCRYPT_P as i64,
            _extra: Default::default(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct KVStoreTable {
    primary_namespace: String,
    secondary_namespace: String,
    key: String,
    value: String, // hex encoded bytea
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct MintTable {
    mint_url: String,
    name: Option<String>,
    pubkey: Option<String>,
    version: Option<String>,
    description: Option<String>,
    description_long: Option<String>,
    contact: Option<String>,
    nuts: Option<String>,
    icon_url: Option<String>,
    urls: Option<String>,
    motd: Option<String>,
    mint_time: Option<i64>,
    tos_url: Option<String>,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl MintTable {
    fn from_info(mint_url: MintUrl, info: MintInfo) -> Result<Self, DatabaseError> {
        Ok(Self {
            mint_url: mint_url.to_string(),
            name: info.name,
            pubkey: info.pubkey.map(|p| hex::encode(p.to_bytes())),
            version: info
                .version
                .map(|v| serde_json::to_string(&v))
                .transpose()?,
            description: info.description,
            description_long: info.description_long,
            contact: info
                .contact
                .map(|c| serde_json::to_string(&c))
                .transpose()?,
            nuts: Some(serde_json::to_string(&info.nuts)?),
            icon_url: info.icon_url,
            urls: info.urls.map(|u| serde_json::to_string(&u)).transpose()?,
            motd: info.motd,
            mint_time: info.time.map(|t| t as i64),
            tos_url: info.tos_url,
            _extra: Default::default(),
        })
    }
}

impl TryInto<MintInfo> for MintTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<MintInfo, Self::Error> {
        // Helper to filter empty strings before JSON parsing
        fn parse_json_field<T: serde::de::DeserializeOwned>(
            field: Option<String>,
        ) -> Result<Option<T>, serde_json::Error> {
            match field {
                Some(s) if !s.trim().is_empty() => {
                    let s = s.trim();
                    match serde_json::from_str::<T>(s) {
                        Ok(v) => Ok(Some(v)),
                        Err(e) => {
                            // If it fails to parse, try wrapping it in quotes in case it's a bare string
                            // but only if it doesn't already look like a JSON object or array
                            if !s.starts_with('{') && !s.starts_with('[') && !s.starts_with('"') {
                                let quoted = format!("\"{}\"", s);
                                if let Ok(v) = serde_json::from_str::<T>(&quoted) {
                                    return Ok(Some(v));
                                }
                            }
                            Err(e)
                        }
                    }
                }
                _ => Ok(None),
            }
        }

        Ok(MintInfo {
            name: self.name,
            pubkey: self
                .pubkey
                .map(|p| {
                    PublicKey::from_hex(&p)
                        .map_err(|_| DatabaseError::Internal("Invalid pubkey hex".into()))
                })
                .transpose()?,
            version: parse_json_field(self.version)?,
            description: self.description,
            description_long: self.description_long,
            contact: parse_json_field(self.contact)?,
            nuts: parse_json_field(self.nuts)?.unwrap_or_default(),
            icon_url: self.icon_url,
            urls: parse_json_field(self.urls)?,
            motd: self.motd,
            time: self.mint_time.map(|t| t as u64),
            tos_url: self.tos_url,
            // Not persisted: a runtime hint the mint recomputes, refreshed with /v1/info.
            max_array_length: None,
            // Not persisted: `None` until the next /v1/info fetch.
            demo: None,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct KeySetTable {
    mint_url: String,
    id: String,
    unit: String,
    active: bool,
    input_fee_ppk: i64,
    final_expiry: Option<i64>,
    keyset_u32: Option<i64>,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl KeySetTable {
    fn from_info(mint_url: MintUrl, info: KeySetInfo) -> Result<Self, DatabaseError> {
        Ok(Self {
            mint_url: mint_url.to_string(),
            id: info.id.to_string(),
            unit: info.unit.to_string(),
            active: info.active,
            input_fee_ppk: info.input_fee_ppk as i64,
            final_expiry: info.final_expiry.map(|v| v as i64),
            keyset_u32: Some(u32::from(info.id) as i64),
            _extra: Default::default(),
        })
    }
}

impl TryInto<KeySetInfo> for KeySetTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<KeySetInfo, Self::Error> {
        Ok(KeySetInfo {
            id: Id::from_str(&self.id).map_err(|_| DatabaseError::InvalidKeysetId)?,
            unit: CurrencyUnit::from_str(&self.unit)
                .map_err(|_| DatabaseError::Internal("Invalid unit".into()))?,
            active: self.active,
            input_fee_ppk: self.input_fee_ppk as u64,
            final_expiry: self.final_expiry.map(|v| v as u64),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct P2PKSigningKeyTable {
    pubkey: String,
    derivation_index: i64,
    derivation_path: String,
    created_time: i64,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl TryInto<wallet::P2PKSigningKey> for P2PKSigningKeyTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<wallet::P2PKSigningKey, Self::Error> {
        Ok(wallet::P2PKSigningKey {
            pubkey: PublicKey::from_hex(&self.pubkey)
                .map_err(|_| DatabaseError::Internal("Invalid pubkey hex".into()))?,
            derivation_path: DerivationPath::from_str(&self.derivation_path)
                .map_err(|_| DatabaseError::Internal("Invalid derivation path".into()))?,
            derivation_index: self.derivation_index as u32,
            created_time: self.created_time as u64,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct KeyTable {
    id: String,
    keys: String, // json string
    keyset_u32: Option<i64>,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl KeyTable {
    fn from_keyset(keyset: &KeySet) -> Result<Self, DatabaseError> {
        Ok(Self {
            id: keyset.id.to_string(),
            keys: serde_json::to_string(&keyset.keys)?,
            keyset_u32: Some(u32::from(keyset.id) as i64),
            _extra: Default::default(),
        })
    }
}

impl TryInto<Keys> for KeyTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<Keys, Self::Error> {
        Ok(serde_json::from_str(&self.keys)?)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct MintQuoteTable {
    id: String,
    mint_url: String,
    amount: i64,
    unit: String,
    request: Option<String>,
    state: String,
    expiry: i64,
    secret_key: Option<String>,
    payment_method: String,
    amount_issued: i64,
    amount_paid: i64,
    #[serde(default)]
    updated_at: i64,
    #[serde(default)]
    used_by_operation: Option<String>,
    #[serde(default)]
    version: Option<i32>,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct MintQuoteUpdate<'a> {
    id: &'a str,
    mint_url: &'a str,
    amount: i64,
    unit: &'a str,
    request: Option<&'a str>,
    state: &'a str,
    expiry: i64,
    secret_key: Option<&'a str>,
    payment_method: &'a str,
    amount_issued: i64,
    amount_paid: i64,
    updated_at: i64,
    version: i32,
}

impl MintQuoteTable {
    fn as_update(&self, new_version: u32) -> MintQuoteUpdate<'_> {
        let Self {
            id,
            mint_url,
            amount,
            unit,
            request,
            state,
            expiry,
            secret_key,
            payment_method,
            amount_issued,
            amount_paid,
            updated_at,
            used_by_operation: _,
            version: _,
            _extra: _,
        } = self;

        MintQuoteUpdate {
            id,
            mint_url,
            amount: *amount,
            unit,
            request: request.as_deref(),
            state,
            expiry: *expiry,
            secret_key: secret_key.as_deref(),
            payment_method,
            amount_issued: *amount_issued,
            amount_paid: *amount_paid,
            updated_at: *updated_at,
            version: new_version as i32,
        }
    }
}

impl TryInto<MintQuote> for MintQuoteTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<MintQuote, Self::Error> {
        Ok(MintQuote {
            id: self.id,
            mint_url: MintUrl::from_str(&self.mint_url)
                .map_err(|e| DatabaseError::Internal(e.to_string()))?,
            amount: Some(cdk_common::Amount::from(self.amount as u64)),
            unit: CurrencyUnit::from_str(&self.unit)
                .map_err(|_| DatabaseError::Internal("Invalid unit".into()))?,
            request: self
                .request
                .ok_or(DatabaseError::Internal("Missing request".into()))?,
            state: cdk_common::nuts::MintQuoteState::from_str(&self.state)
                .map_err(|_| DatabaseError::Internal("Invalid state".into()))?,
            expiry: self.expiry as u64,
            secret_key: self
                .secret_key
                .map(|k| cdk_common::nuts::SecretKey::from_str(&k))
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid secret key".into()))?,
            payment_method: cdk_common::PaymentMethod::from_str(&self.payment_method)
                .map_err(|_| DatabaseError::Internal("Invalid payment method".into()))?,
            amount_issued: cdk_common::Amount::from(self.amount_issued as u64),
            amount_paid: cdk_common::Amount::from(self.amount_paid as u64),
            updated_at: self.updated_at as u64,
            estimated_blocks: None,
            used_by_operation: self.used_by_operation,
            version: self.version.unwrap_or(0) as u32,
        })
    }
}

impl TryFrom<MintQuote> for MintQuoteTable {
    type Error = DatabaseError;
    fn try_from(q: MintQuote) -> Result<Self, Self::Error> {
        Ok(Self {
            id: q.id,
            mint_url: q.mint_url.to_string(),
            amount: q.amount.map(|a| a.to_u64() as i64).unwrap_or(0),
            unit: q.unit.to_string(),
            request: Some(q.request),
            state: q.state.to_string(),
            expiry: q.expiry as i64,
            secret_key: q.secret_key.map(|key| key.to_secret_hex()),
            payment_method: q.payment_method.to_string(),
            amount_issued: q.amount_issued.to_u64() as i64,
            amount_paid: q.amount_paid.to_u64() as i64,
            updated_at: q.updated_at as i64,
            used_by_operation: q.used_by_operation,
            version: Some(q.version as i32),
            _extra: Default::default(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct MeltQuoteTable {
    id: String,
    unit: String,
    amount: i64,
    request: String,
    fee_reserve: i64,
    state: String,
    expiry: i64,
    /// Left out when `None`, so an update without a payment proof keeps the
    /// stored one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payment_proof: Option<String>,
    payment_method: String,
    #[serde(default)]
    estimated_blocks: Option<i64>,
    #[serde(default)]
    fee_index: Option<i64>,
    #[serde(default)]
    mint_url: Option<String>,
    #[serde(default)]
    used_by_operation: Option<String>,
    #[serde(default)]
    version: Option<i32>,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct MeltQuoteUpdate<'a> {
    id: &'a str,
    unit: &'a str,
    amount: i64,
    request: &'a str,
    fee_reserve: i64,
    state: &'a str,
    expiry: i64,
    /// Left out when `None`, so an update without a payment proof keeps the
    /// stored one
    #[serde(skip_serializing_if = "Option::is_none")]
    payment_proof: Option<&'a str>,
    payment_method: &'a str,
    estimated_blocks: Option<i64>,
    fee_index: Option<i64>,
    mint_url: Option<&'a str>,
    version: i32,
}

impl MeltQuoteTable {
    fn as_update(&self, new_version: u32) -> MeltQuoteUpdate<'_> {
        let Self {
            id,
            unit,
            amount,
            request,
            fee_reserve,
            state,
            expiry,
            payment_proof,
            payment_method,
            estimated_blocks,
            fee_index,
            mint_url,
            used_by_operation: _,
            version: _,
            _extra: _,
        } = self;

        MeltQuoteUpdate {
            id,
            unit,
            amount: *amount,
            request,
            fee_reserve: *fee_reserve,
            state,
            expiry: *expiry,
            payment_proof: payment_proof.as_deref(),
            payment_method,
            estimated_blocks: *estimated_blocks,
            fee_index: *fee_index,
            mint_url: mint_url.as_deref(),
            version: new_version as i32,
        }
    }
}

impl TryInto<wallet::MeltQuote> for MeltQuoteTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<wallet::MeltQuote, Self::Error> {
        Ok(wallet::MeltQuote {
            id: self.id,
            mint_url: self
                .mint_url
                .as_deref()
                .map(cdk_common::mint_url::MintUrl::from_str)
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid mint URL".into()))?,
            unit: CurrencyUnit::from_str(&self.unit)
                .map_err(|_| DatabaseError::Internal("Invalid unit".into()))?,
            amount: cdk_common::Amount::from(self.amount as u64),
            request: self.request,
            fee_reserve: cdk_common::Amount::from(self.fee_reserve as u64),
            state: cdk_common::nuts::MeltQuoteState::from_str(&self.state)
                .map_err(|_| DatabaseError::Internal("Invalid state".into()))?,
            expiry: self.expiry as u64,
            payment_proof: self.payment_proof,
            payment_method: cdk_common::PaymentMethod::from_str(&self.payment_method)
                .map_err(|_| DatabaseError::Internal("Invalid payment method".into()))?,
            estimated_blocks: self
                .estimated_blocks
                .map(u32::try_from)
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid estimated_blocks".into()))?,
            fee_index: self
                .fee_index
                .map(u32::try_from)
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid fee_index".into()))?,
            used_by_operation: self.used_by_operation,
            version: self.version.unwrap_or(0) as u32,
        })
    }
}

impl TryFrom<wallet::MeltQuote> for MeltQuoteTable {
    type Error = DatabaseError;
    fn try_from(q: wallet::MeltQuote) -> Result<Self, Self::Error> {
        Ok(Self {
            id: q.id,
            mint_url: q.mint_url.map(|u| u.to_string()),
            unit: q.unit.to_string(),
            amount: q.amount.to_u64() as i64,
            request: q.request,
            fee_reserve: q.fee_reserve.to_u64() as i64,
            state: q.state.to_string(),
            expiry: q.expiry as i64,
            payment_proof: q.payment_proof,
            payment_method: q.payment_method.to_string(),
            estimated_blocks: q.estimated_blocks.map(i64::from),
            fee_index: q.fee_index.map(i64::from),
            used_by_operation: q.used_by_operation,
            version: Some(q.version as i32),
            _extra: Default::default(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ProofTable {
    y: String,
    mint_url: String,
    state: String,
    spending_condition: Option<String>,
    unit: String,
    #[serde(default)]
    derivation_index: Option<i64>,
    amount: i64,
    keyset_id: String,
    secret: String,
    c: String,
    witness: Option<String>,
    dleq_e: Option<String>,
    dleq_s: Option<String>,
    dleq_r: Option<String>,
    #[serde(default)]
    used_by_operation: Option<String>,
    #[serde(default)]
    created_by_operation: Option<String>,
    #[serde(default)]
    p2pk_e: Option<String>,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl TryInto<ProofInfo> for ProofTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<ProofInfo, Self::Error> {
        let y = PublicKey::from_hex(&self.y)
            .map_err(|_| DatabaseError::Internal("Invalid y".into()))?;
        let c = PublicKey::from_hex(&self.c)
            .map_err(|_| DatabaseError::Internal("Invalid c".into()))?;
        Ok(ProofInfo {
            y,
            mint_url: MintUrl::from_str(&self.mint_url)
                .map_err(|e| DatabaseError::Internal(e.to_string()))?,
            state: cdk_common::nuts::State::from_str(&self.state)
                .map_err(|_| DatabaseError::Internal("Invalid state".into()))?,
            spending_condition: self
                .spending_condition
                .filter(|s| !s.trim().is_empty())
                .map(|s| serde_json::from_str(&s))
                .transpose()?,
            unit: CurrencyUnit::from_str(&self.unit)
                .map_err(|_| DatabaseError::Internal("Invalid unit".into()))?,
            derivation_index: self
                .derivation_index
                .map(u32::try_from)
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid derivation index".to_owned()))?,
            proof: cdk_common::Proof {
                amount: cdk_common::Amount::from(self.amount as u64),
                keyset_id: Id::from_str(&self.keyset_id)
                    .map_err(|_| DatabaseError::InvalidKeysetId)?,
                secret: Secret::from_str(&self.secret)
                    .map_err(|_| DatabaseError::Internal("Invalid secret".into()))?,
                c,
                witness: self
                    .witness
                    .filter(|w| !w.trim().is_empty())
                    .map(|w| serde_json::from_str(&w))
                    .transpose()?,
                dleq: match (self.dleq_e, self.dleq_s, self.dleq_r) {
                    (Some(e), Some(s), Some(r)) => Some(cdk_common::ProofDleq {
                        e: cdk_common::SecretKey::from_hex(&e)
                            .map_err(|_| DatabaseError::Internal("Invalid dleq_e".into()))?,
                        s: cdk_common::SecretKey::from_hex(&s)
                            .map_err(|_| DatabaseError::Internal("Invalid dleq_s".into()))?,
                        r: cdk_common::SecretKey::from_hex(&r)
                            .map_err(|_| DatabaseError::Internal("Invalid dleq_r".into()))?,
                    }),
                    _ => None,
                },
                p2pk_e: self
                    .p2pk_e
                    .map(|s| PublicKey::from_hex(&s))
                    .transpose()
                    .map_err(|_| DatabaseError::Internal("Invalid p2pk_e".into()))?,
            },
            used_by_operation: self
                .used_by_operation
                .map(|s| uuid::Uuid::parse_str(&s))
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid used_by_operation uuid".into()))?,
            created_by_operation: self
                .created_by_operation
                .map(|s| uuid::Uuid::parse_str(&s))
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid created_by_operation uuid".into()))?,
        })
    }
}

impl TryFrom<ProofInfo> for ProofTable {
    type Error = DatabaseError;
    fn try_from(p: ProofInfo) -> Result<Self, Self::Error> {
        Ok(Self {
            y: hex::encode(p.y.to_bytes()),
            mint_url: p.mint_url.to_string(),
            state: p.state.to_string(),
            spending_condition: p
                .spending_condition
                .map(|s| serde_json::to_string(&s))
                .transpose()?,
            unit: p.unit.to_string(),
            derivation_index: p.derivation_index.map(i64::from),
            amount: p.proof.amount.to_u64() as i64,
            keyset_id: p.proof.keyset_id.to_string(),
            secret: p.proof.secret.to_string(),
            c: hex::encode(p.proof.c.to_bytes()),
            witness: p
                .proof
                .witness
                .map(|w| serde_json::to_string(&w))
                .transpose()?,
            dleq_e: p
                .proof
                .dleq
                .as_ref()
                .map(|d| hex::encode(d.e.to_secret_bytes())),
            dleq_s: p
                .proof
                .dleq
                .as_ref()
                .map(|d| hex::encode(d.s.to_secret_bytes())),
            dleq_r: p
                .proof
                .dleq
                .as_ref()
                .map(|d| hex::encode(d.r.to_secret_bytes())),
            used_by_operation: p.used_by_operation.map(|u| u.to_string()),
            created_by_operation: p.created_by_operation.map(|u| u.to_string()),
            p2pk_e: p.proof.p2pk_e.map(|e| hex::encode(e.to_bytes())),
            _extra: Default::default(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct TransactionTable {
    id: String,
    mint_url: String,
    direction: String,
    unit: String,
    amount: i64,
    fee: i64,
    ys: Option<Vec<String>>,
    timestamp: i64,
    memo: Option<String>,
    metadata: Option<String>,
    quote_id: Option<String>,
    payment_request: Option<String>,
    payment_proof: Option<String>,
    payment_method: Option<String>,
    #[serde(default)]
    saga_id: Option<String>,
    #[serde(default = "default_transaction_status")]
    status: String,
    /// Extra fields from other applications (captured during deserialization, ignored during serialization)
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

impl TryInto<Transaction> for TransactionTable {
    type Error = DatabaseError;
    fn try_into(self) -> Result<Transaction, Self::Error> {
        let id_bytes = hex::decode(&self.id)
            .map_err(|_| DatabaseError::Internal("Invalid transaction id hex".into()))?;
        let _id_arr: [u8; 32] = id_bytes
            .try_into()
            .map_err(|_| DatabaseError::Internal("Invalid transaction id len".into()))?;

        let ys = match self.ys {
            Some(strs) => strs
                .into_iter()
                .map(|s| {
                    PublicKey::from_hex(&s)
                        .map_err(|_| DatabaseError::Internal("Invalid y hex".into()))
                })
                .collect::<Result<Vec<_>, _>>()?,
            None => vec![],
        };

        Ok(Transaction {
            mint_url: MintUrl::from_str(&self.mint_url)
                .map_err(|e| DatabaseError::Internal(e.to_string()))?,
            direction: TransactionDirection::from_str(&self.direction)
                .map_err(|_| DatabaseError::Internal("Invalid direction".into()))?,
            unit: CurrencyUnit::from_str(&self.unit)
                .map_err(|_| DatabaseError::Internal("Invalid unit".into()))?,
            amount: cdk_common::Amount::from(self.amount as u64),
            fee: cdk_common::Amount::from(self.fee as u64),
            ys,
            timestamp: self.timestamp as u64,
            memo: self.memo,
            metadata: self
                .metadata
                .filter(|m| !m.trim().is_empty())
                .map(|m| serde_json::from_str(&m))
                .transpose()?
                .unwrap_or_default(),
            quote_id: self.quote_id,
            payment_request: self.payment_request,
            payment_proof: self.payment_proof,
            payment_method: self
                .payment_method
                .map(|p| cdk_common::PaymentMethod::from_str(&p))
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid payment method".into()))?,
            saga_id: self
                .saga_id
                .map(|s| uuid::Uuid::parse_str(&s))
                .transpose()
                .map_err(|_| DatabaseError::Internal("Invalid saga_id uuid".into()))?,
            status: TransactionStatus::from_str(&self.status)
                .map_err(|_| DatabaseError::Internal("Invalid transaction status".into()))?,
        })
    }
}

impl TryFrom<Transaction> for TransactionTable {
    type Error = DatabaseError;
    fn try_from(t: Transaction) -> Result<Self, Self::Error> {
        Ok(Self {
            id: t.id().to_string(),
            mint_url: t.mint_url.to_string(),
            direction: t.direction.to_string(),
            unit: t.unit.to_string(),
            amount: t.amount.to_u64() as i64,
            fee: t.fee.to_u64() as i64,
            ys: Some(t.ys.iter().map(|y| hex::encode(y.to_bytes())).collect()),
            timestamp: t.timestamp as i64,
            memo: t.memo,
            metadata: if t.metadata.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&t.metadata)?)
            },
            quote_id: t.quote_id,
            payment_request: t.payment_request,
            payment_proof: t.payment_proof,
            payment_method: t.payment_method.map(|p| p.to_string()),
            saga_id: t.saga_id.map(|u| u.to_string()),
            status: t.status.to_string(),
            _extra: Default::default(),
        })
    }
}

fn default_transaction_status() -> String {
    TransactionStatus::Completed.to_string()
}

#[derive(Debug, Serialize, Deserialize)]
struct SagaTable {
    id: String,
    data: String, // JSON-serialized WalletSaga
    version: i32,
    completed: bool,
    created_at: i64,
    updated_at: i64,
    /// Extra fields from other applications
    #[serde(default, skip_serializing, flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

/// Response from Supabase Auth sign-up/sign-in
#[derive(Deserialize, Serialize, Clone)]
pub struct SupabaseAuthResponse {
    /// Access token
    pub access_token: String,
    /// Token type
    pub token_type: String,
    /// Expires in
    pub expires_in: Option<i64>,
    /// Refresh token
    pub refresh_token: Option<String>,
    /// User
    pub user: serde_json::Value,
}

impl fmt::Debug for SupabaseAuthResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SupabaseAuthResponse")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("user", &self.user)
            .finish()
    }
}

/// Helper for Supabase Authentication
#[derive(Debug)]
pub struct SupabaseAuth;

impl SupabaseAuth {
    /// Sign up a new user with email and password
    pub async fn signup(
        url: &Url,
        api_key: &str,
        email: &str,
        password: &str,
    ) -> Result<SupabaseAuthResponse, Error> {
        let auth_url = url
            .join("auth/v1/signup")
            .map_err(|e| Error::Supabase(format!("Invalid auth URL: {}", e)))?;

        let client = Client::new();
        let body = serde_json::json!({
            "email": email,
            "password": password
        });

        let response = client
            .post(auth_url)
            .header("apikey", api_key)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::Supabase(format!(
                "Supabase signup failed: HTTP {} - {}",
                status, text
            )));
        }

        response.json().await.map_err(Error::Reqwest)
    }

    /// Sign in a user with email and password
    pub async fn signin(
        url: &Url,
        api_key: &str,
        email: &str,
        password: &str,
    ) -> Result<SupabaseAuthResponse, Error> {
        let auth_url = url
            .join("auth/v1/token?grant_type=password")
            .map_err(|e| Error::Supabase(format!("Invalid auth URL: {}", e)))?;

        let client = Client::new();
        let body = serde_json::json!({
            "email": email,
            "password": password
        });

        let response = client
            .post(auth_url)
            .header("apikey", api_key)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(Error::Reqwest)?;

        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::Supabase(format!(
                "Supabase signin failed: HTTP {} - {}",
                status, text
            )));
        }

        response.json().await.map_err(Error::Reqwest)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use bitcoin::base64::engine::general_purpose;
    use bitcoin::base64::Engine as _;
    use cdk_common::database::{Error as DatabaseError, WalletDatabase};
    #[cfg(feature = "integration-tests")]
    use cdk_common::wallet_db_test;
    use mockito::Matcher;
    use serde_json::json;
    use url::Url;

    use super::*;
    #[cfg(feature = "integration-tests")]
    use crate::Error;

    #[test]
    fn token_response_debug_redacts_tokens() {
        let access_token = "supabase-internal-access-token";
        let refresh_token = "supabase-internal-refresh-token";
        let response = SupabaseTokenResponse {
            access_token: access_token.to_string(),
            refresh_token: Some(refresh_token.to_string()),
            expires_in: Some(3_600),
            _token_type: (),
        };

        let debug = format!("{response:?}");

        assert!(debug.contains("expires_in: Some(3600)"));
        assert!(!debug.contains(access_token));
        assert!(!debug.contains(refresh_token));
    }

    #[test]
    fn auth_response_debug_redacts_tokens() {
        let access_token = "supabase-public-access-token";
        let refresh_token = "supabase-public-refresh-token";
        let response = SupabaseAuthResponse {
            access_token: access_token.to_string(),
            token_type: "bearer".to_string(),
            expires_in: Some(3_600),
            refresh_token: Some(refresh_token.to_string()),
            user: json!({"id": "public-user-id"}),
        };

        let debug = format!("{response:?}");

        assert!(debug.contains("public-user-id"));
        assert!(!debug.contains(access_token));
        assert!(!debug.contains(refresh_token));
    }

    #[test]
    fn melt_quote_row_without_payment_proof_leaves_the_column_out() {
        let mut quote = wallet::MeltQuote {
            id: "quote".to_string(),
            mint_url: None,
            unit: CurrencyUnit::Sat,
            amount: cdk_common::Amount::from(1000),
            request: "lnbc1000...".to_string(),
            fee_reserve: cdk_common::Amount::from(10),
            state: cdk_common::MeltQuoteState::Paid,
            expiry: 2_000_000_000,
            payment_proof: None,
            estimated_blocks: None,
            fee_index: None,
            payment_method: cdk_common::PaymentMethod::from_str("bolt11").unwrap(),
            used_by_operation: None,
            version: 0,
        };

        // The update PATCH must not send `"payment_proof": null`, which would
        // clear a stored payment proof.
        let row: MeltQuoteTable = quote.clone().try_into().unwrap();
        let body = serde_json::to_value(&row).unwrap();
        assert!(body.get("payment_proof").is_none());

        quote.payment_proof = Some("preimage".to_string());
        let row: MeltQuoteTable = quote.try_into().unwrap();
        let body = serde_json::to_value(&row).unwrap();
        assert_eq!(body["payment_proof"], json!("preimage"));

        let row: MeltQuoteTable = serde_json::from_value(body).unwrap();
        let quote: wallet::MeltQuote = row.try_into().unwrap();
        assert_eq!(quote.payment_proof.as_deref(), Some("preimage"));
    }

    #[tokio::test]
    async fn wallet_database_debug_redacts_credentials() {
        let api_key = "supabase-api-key-secret";
        let url_secret = "supabase-url-secret";
        let url = Url::parse(&format!(
            "https://user:{url_secret}@example.supabase.co/rest/v1?token={url_secret}"
        ))
        .expect("valid Supabase URL");
        let database = SupabaseWalletDatabase::new(url, api_key.to_string())
            .await
            .expect("database construction should succeed");

        let debug = format!("{database:?}");

        assert!(debug.contains("https://example.supabase.co/rest/v1"));
        assert!(!debug.contains(api_key));
        assert!(!debug.contains(url_secret));
    }

    #[test]
    fn mint_quote_table_round_trip_preserves_secret_key_hex() {
        let secret_key = cdk_common::nuts::SecretKey::generate();
        let secret_hex = secret_key.to_secret_hex();
        let quote = MintQuote {
            id: "quote-with-secret-key".to_string(),
            mint_url: MintUrl::from_str("https://example.com").expect("valid mint URL"),
            payment_method: cdk_common::PaymentMethod::BOLT11,
            amount: Some(cdk_common::Amount::from(1)),
            unit: CurrencyUnit::Sat,
            request: "lnbc1test".to_string(),
            state: cdk_common::nuts::MintQuoteState::Unpaid,
            expiry: 1,
            secret_key: Some(secret_key.clone()),
            amount_issued: cdk_common::Amount::ZERO,
            amount_paid: cdk_common::Amount::ZERO,
            updated_at: 0,
            estimated_blocks: None,
            used_by_operation: None,
            version: 0,
        };

        let table = MintQuoteTable::try_from(quote).expect("quote converts to table row");
        assert_eq!(table.secret_key.as_deref(), Some(secret_hex.as_str()));

        let round_trip: MintQuote = table.try_into().expect("table row converts to quote");
        assert_eq!(round_trip.secret_key, Some(secret_key));
    }

    #[tokio::test]
    async fn add_mint_quote_patch_omits_used_by_operation_and_insert_keeps_it() {
        let mut server = mockito::Server::new_async().await;
        let db =
            SupabaseWalletDatabase::new(Url::parse(&server.url()).unwrap(), "anon-key".to_owned())
                .await
                .unwrap();

        let make_quote = |id: &str, used_by_operation: Option<String>, version: u32| MintQuote {
            id: id.to_string(),
            mint_url: MintUrl::from_str("https://example.com").unwrap(),
            payment_method: cdk_common::PaymentMethod::BOLT11,
            amount: Some(cdk_common::Amount::from(100)),
            unit: CurrencyUnit::Sat,
            request: "lnbc100...".to_string(),
            state: cdk_common::nuts::MintQuoteState::Paid,
            expiry: 2_000_000_000,
            secret_key: None,
            amount_issued: cdk_common::Amount::ZERO,
            amount_paid: cdk_common::Amount::from(100),
            updated_at: 10,
            estimated_blocks: None,
            used_by_operation,
            version,
        };

        // 1. Update with used_by_operation: None must NOT send used_by_operation in PATCH
        let quote_none = make_quote("mint-q-1", None, 0);
        let expected_patch_body = serde_json::to_value(
            MintQuoteTable::try_from(quote_none.clone())
                .unwrap()
                .as_update(1),
        )
        .unwrap();
        assert!(expected_patch_body.get("used_by_operation").is_none());

        let patch_none = server
            .mock("PATCH", "/rest/v1/mint_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.mint-q-1".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.0".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .match_body(Matcher::Json(expected_patch_body.clone()))
            .with_status(200)
            .with_body(r#"[{"id":"mint-q-1"}]"#)
            .create_async()
            .await;

        db.add_mint_quote(quote_none).await.unwrap();
        patch_none.assert_async().await;

        // 2. Update with stale used_by_operation: Some(...) must also NOT send used_by_operation
        let quote_stale_owner = make_quote("mint-q-1", Some("old-op".to_string()), 1);
        let expected_patch_stale = serde_json::to_value(
            MintQuoteTable::try_from(quote_stale_owner.clone())
                .unwrap()
                .as_update(2),
        )
        .unwrap();
        assert!(expected_patch_stale.get("used_by_operation").is_none());

        let patch_stale = server
            .mock("PATCH", "/rest/v1/mint_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.mint-q-1".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.1".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .match_body(Matcher::Json(expected_patch_stale))
            .with_status(200)
            .with_body(r#"[{"id":"mint-q-1"}]"#)
            .create_async()
            .await;

        db.add_mint_quote(quote_stale_owner).await.unwrap();
        patch_stale.assert_async().await;

        // 3. New insert (PATCH returns []) must still include used_by_operation in POST
        let new_quote = make_quote("mint-q-new", Some("initial-op".to_string()), 0);
        let expected_insert_body =
            serde_json::to_value(MintQuoteTable::try_from(new_quote.clone()).unwrap()).unwrap();
        assert_eq!(
            expected_insert_body["used_by_operation"],
            json!("initial-op")
        );
        assert_eq!(expected_insert_body["version"], json!(0));

        let patch_miss = server
            .mock("PATCH", "/rest/v1/mint_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.mint-q-new".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.0".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;
        let insert_new = server
            .mock("POST", "/rest/v1/mint_quote")
            .match_body(Matcher::Json(expected_insert_body))
            .with_status(201)
            .with_body("")
            .create_async()
            .await;

        db.add_mint_quote(new_quote).await.unwrap();
        patch_miss.assert_async().await;
        insert_new.assert_async().await;
    }

    #[tokio::test]
    async fn add_melt_quote_patch_omits_used_by_operation_and_insert_keeps_it() {
        let mut server = mockito::Server::new_async().await;
        let db =
            SupabaseWalletDatabase::new(Url::parse(&server.url()).unwrap(), "anon-key".to_owned())
                .await
                .unwrap();

        let make_quote =
            |id: &str, used_by_operation: Option<String>, version: u32| wallet::MeltQuote {
                id: id.to_string(),
                mint_url: Some(MintUrl::from_str("https://example.com").unwrap()),
                unit: CurrencyUnit::Sat,
                amount: cdk_common::Amount::from(1000),
                request: "lnbc1000...".to_string(),
                fee_reserve: cdk_common::Amount::from(10),
                state: cdk_common::MeltQuoteState::Paid,
                expiry: 2_000_000_000,
                payment_proof: None,
                estimated_blocks: None,
                fee_index: None,
                payment_method: cdk_common::PaymentMethod::BOLT11,
                used_by_operation,
                version,
            };

        // 1. Update with used_by_operation: None must NOT send used_by_operation or payment_proof
        let quote_none = make_quote("melt-q-1", None, 0);
        let expected_patch_body = serde_json::to_value(
            MeltQuoteTable::try_from(quote_none.clone())
                .unwrap()
                .as_update(1),
        )
        .unwrap();
        assert!(expected_patch_body.get("used_by_operation").is_none());
        assert!(expected_patch_body.get("payment_proof").is_none());

        let patch_none = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-q-1".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.0".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .match_body(Matcher::Json(expected_patch_body))
            .with_status(200)
            .with_body(r#"[{"id":"melt-q-1"}]"#)
            .create_async()
            .await;

        db.add_melt_quote(quote_none).await.unwrap();
        patch_none.assert_async().await;

        // 2. Update with stale used_by_operation: Some(...) and payment_proof: Some(...)
        // must omit used_by_operation while sending the new payment_proof
        let mut quote_stale_owner = make_quote("melt-q-1", Some("old-op".to_string()), 1);
        quote_stale_owner.payment_proof = Some("preimage".to_string());
        let expected_patch_stale = serde_json::to_value(
            MeltQuoteTable::try_from(quote_stale_owner.clone())
                .unwrap()
                .as_update(2),
        )
        .unwrap();
        assert!(expected_patch_stale.get("used_by_operation").is_none());
        assert_eq!(expected_patch_stale["payment_proof"], json!("preimage"));

        let patch_stale = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-q-1".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.1".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .match_body(Matcher::Json(expected_patch_stale))
            .with_status(200)
            .with_body(r#"[{"id":"melt-q-1"}]"#)
            .create_async()
            .await;

        db.add_melt_quote(quote_stale_owner).await.unwrap();
        patch_stale.assert_async().await;

        // 3. New insert (PATCH returns []) must still include used_by_operation in POST
        let new_quote = make_quote("melt-q-new", Some("initial-op".to_string()), 0);
        let expected_insert_body =
            serde_json::to_value(MeltQuoteTable::try_from(new_quote.clone()).unwrap()).unwrap();
        assert_eq!(
            expected_insert_body["used_by_operation"],
            json!("initial-op")
        );
        assert_eq!(expected_insert_body["version"], json!(0));

        let patch_miss = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-q-new".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.0".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;
        let insert_new = server
            .mock("POST", "/rest/v1/melt_quote")
            .match_body(Matcher::Json(expected_insert_body))
            .with_status(201)
            .with_body("")
            .create_async()
            .await;

        db.add_melt_quote(new_quote).await.unwrap();
        patch_miss.assert_async().await;
        insert_new.assert_async().await;

        // 4. Malformed representation from PATCH must fail without falling through
        // to POST or echoing raw response body contents into the error message
        let bad_quote = make_quote("melt-q-bad", None, 0);
        let sentinel = "secret-preimage-do-not-leak";
        let patch_bad = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-q-bad".to_string()),
                Matcher::UrlEncoded("version".to_string(), "eq.0".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body(format!(
                r#"[{{"id":"melt-q-bad","payment_proof":"{sentinel}""#
            ))
            .create_async()
            .await;
        let post_unexpected = server
            .mock("POST", "/rest/v1/melt_quote")
            .expect(0)
            .create_async()
            .await;

        let err = db.add_melt_quote(bad_quote).await.unwrap_err();
        assert!(matches!(err, DatabaseError::Internal(_)));
        assert!(!err.to_string().contains(sentinel));
        patch_bad.assert_async().await;
        post_unexpected.assert_async().await;
    }

    #[tokio::test]
    async fn reserve_mint_and_melt_quote_use_returning_row_count() {
        let mut server = mockito::Server::new_async().await;
        let db =
            SupabaseWalletDatabase::new(Url::parse(&server.url()).unwrap(), "anon-key".to_owned())
                .await
                .unwrap();

        let op_a = uuid::Uuid::new_v4();
        let op_a_str = op_a.to_string();

        // Mint quote: 1. Successful reservation finishes in one PATCH without a follow-up GET
        let mint_patch_ok = server
            .mock("PATCH", "/rest/v1/mint_quote")
            .match_header("prefer", "return=representation")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.mint-r-1".to_string()),
                Matcher::UrlEncoded("used_by_operation".to_string(), "is.null".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .match_body(Matcher::Json(json!({ "used_by_operation": op_a_str })))
            .with_status(200)
            .with_body(r#"[{"id":"mint-r-1"}]"#)
            .create_async()
            .await;
        let mint_get_unexpected = server
            .mock("GET", "/rest/v1/mint_quote")
            .expect(0)
            .create_async()
            .await;

        db.reserve_mint_quote("mint-r-1", &op_a).await.unwrap();
        mint_patch_ok.assert_async().await;
        mint_get_unexpected.assert_async().await;

        // Mint quote: 2. Already reserved (even by the same operation) returns QuoteAlreadyInUse
        let mint_patch_miss = server
            .mock("PATCH", "/rest/v1/mint_quote")
            .match_header("prefer", "return=representation")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.mint-r-2".to_string()),
                Matcher::UrlEncoded("used_by_operation".to_string(), "is.null".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;
        let mint_get_existing = server
            .mock("GET", "/rest/v1/mint_quote")
            .match_query(Matcher::UrlEncoded(
                "id".to_string(),
                "eq.mint-r-2".to_string(),
            ))
            .with_status(200)
            .with_body(
                json!([{
                    "id": "mint-r-2",
                    "mint_url": "https://example.com",
                    "amount": 100,
                    "unit": "sat",
                    "request": "lnbc100...",
                    "state": "UNPAID",
                    "expiry": 2_000_000_000,
                    "secret_key": null,
                    "payment_method": "bolt11",
                    "amount_issued": 0,
                    "amount_paid": 0,
                    "updated_at": 0,
                    "used_by_operation": op_a_str,
                    "version": 0
                }])
                .to_string(),
            )
            .create_async()
            .await;

        let err = db.reserve_mint_quote("mint-r-2", &op_a).await;
        assert!(matches!(err, Err(DatabaseError::QuoteAlreadyInUse)));
        mint_patch_miss.assert_async().await;
        mint_get_existing.assert_async().await;

        // Mint quote: 3. Missing quote returns UnknownQuote
        let mint_patch_missing = server
            .mock("PATCH", "/rest/v1/mint_quote")
            .match_header("prefer", "return=representation")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.mint-missing".to_string()),
                Matcher::UrlEncoded("used_by_operation".to_string(), "is.null".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;
        let mint_get_missing = server
            .mock("GET", "/rest/v1/mint_quote")
            .match_query(Matcher::UrlEncoded(
                "id".to_string(),
                "eq.mint-missing".to_string(),
            ))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;

        let err = db.reserve_mint_quote("mint-missing", &op_a).await;
        assert!(matches!(err, Err(DatabaseError::UnknownQuote)));
        mint_patch_missing.assert_async().await;
        mint_get_missing.assert_async().await;

        // Melt quote: 1. Successful reservation finishes in one PATCH without a follow-up GET
        let melt_patch_ok = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_header("prefer", "return=representation")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-r-1".to_string()),
                Matcher::UrlEncoded("used_by_operation".to_string(), "is.null".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .match_body(Matcher::Json(json!({ "used_by_operation": op_a_str })))
            .with_status(200)
            .with_body(r#"[{"id":"melt-r-1"}]"#)
            .create_async()
            .await;
        let melt_get_unexpected = server
            .mock("GET", "/rest/v1/melt_quote")
            .expect(0)
            .create_async()
            .await;

        db.reserve_melt_quote("melt-r-1", &op_a).await.unwrap();
        melt_patch_ok.assert_async().await;
        melt_get_unexpected.assert_async().await;

        // Melt quote: 2. Already reserved (even by the same operation) returns QuoteAlreadyInUse
        let melt_patch_miss = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_header("prefer", "return=representation")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-r-2".to_string()),
                Matcher::UrlEncoded("used_by_operation".to_string(), "is.null".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;
        let melt_get_existing = server
            .mock("GET", "/rest/v1/melt_quote")
            .match_query(Matcher::UrlEncoded(
                "id".to_string(),
                "eq.melt-r-2".to_string(),
            ))
            .with_status(200)
            .with_body(
                json!([{
                    "id": "melt-r-2",
                    "unit": "sat",
                    "amount": 1000,
                    "request": "lnbc1000...",
                    "fee_reserve": 10,
                    "state": "UNPAID",
                    "expiry": 2_000_000_000,
                    "payment_method": "bolt11",
                    "used_by_operation": op_a_str,
                    "version": 0
                }])
                .to_string(),
            )
            .create_async()
            .await;

        let err = db.reserve_melt_quote("melt-r-2", &op_a).await;
        assert!(matches!(err, Err(DatabaseError::QuoteAlreadyInUse)));
        melt_patch_miss.assert_async().await;
        melt_get_existing.assert_async().await;

        // Melt quote: 3. Missing quote returns UnknownQuote
        let melt_patch_missing = server
            .mock("PATCH", "/rest/v1/melt_quote")
            .match_header("prefer", "return=representation")
            .match_query(Matcher::AllOf(vec![
                Matcher::UrlEncoded("id".to_string(), "eq.melt-missing".to_string()),
                Matcher::UrlEncoded("used_by_operation".to_string(), "is.null".to_string()),
                Matcher::UrlEncoded("select".to_string(), "id".to_string()),
            ]))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;
        let melt_get_missing = server
            .mock("GET", "/rest/v1/melt_quote")
            .match_query(Matcher::UrlEncoded(
                "id".to_string(),
                "eq.melt-missing".to_string(),
            ))
            .with_status(200)
            .with_body("[]")
            .create_async()
            .await;

        let err = db.reserve_melt_quote("melt-missing", &op_a).await;
        assert!(matches!(err, Err(DatabaseError::UnknownQuote)));
        melt_patch_missing.assert_async().await;
        melt_get_missing.assert_async().await;
    }

    fn extract_schema_versions(schema_sql: &str) -> Vec<u32> {
        const PREFIX: &str = "VALUES ('schema_version', '";

        schema_sql
            .lines()
            .filter_map(|line| {
                let start = line.find(PREFIX)? + PREFIX.len();
                let end = line[start..].find('\'')? + start;
                line[start..end].parse().ok()
            })
            .collect()
    }

    fn schema_info_query() -> Matcher {
        Matcher::AllOf(vec![
            Matcher::UrlEncoded("key".to_string(), "eq.schema_version".to_string()),
            Matcher::UrlEncoded("select".to_string(), "value".to_string()),
        ])
    }

    fn encryption_metadata_query() -> Matcher {
        Matcher::AllOf(vec![
            Matcher::UrlEncoded(
                "select".to_string(),
                "version,kdf,salt,scrypt_log_n,scrypt_r,scrypt_p".to_string(),
            ),
            Matcher::UrlEncoded("limit".to_string(), "1".to_string()),
        ])
    }

    fn jwt_with_expiry(exp: u64) -> String {
        let header = general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload =
            general_purpose::URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp}}}"#).as_bytes());

        format!("{header}.{payload}.signature")
    }

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time should be after unix epoch")
            .as_secs()
    }

    #[test]
    fn supabase_wallet_database_implements_wallet_database() {
        fn assert_wallet_database<T: WalletDatabase<DatabaseError>>() {}

        assert_wallet_database::<SupabaseWalletDatabase>();
    }

    #[tokio::test]
    async fn reserve_derivation_index_uses_atomic_rpc_and_maps_exhaustion() {
        let mut server = mockito::Server::new_async().await;
        let db =
            SupabaseWalletDatabase::new(Url::parse(&server.url()).unwrap(), "anon-key".to_owned())
                .await
                .unwrap();
        let success = server
            .mock("POST", "/rest/v1/rpc/reserve_derivation_index")
            .match_header("authorization", "Bearer anon-key")
            .match_body(Matcher::Json(
                serde_json::json!({"p_namespace": "p2pk", "p_minimum_index": 6}),
            ))
            .with_status(200)
            .with_body("6")
            .create_async()
            .await;
        assert_eq!(db.reserve_derivation_index("p2pk", 6).await.unwrap(), 6);
        success.assert_async().await;
        let exhausted = server
            .mock("POST", "/rest/v1/rpc/reserve_derivation_index")
            .match_body(Matcher::Json(
                serde_json::json!({"p_namespace": "p2pk", "p_minimum_index": 0}),
            ))
            .with_status(400)
            .with_body(r#"{"code":"22003","message":"Derivation counter exhausted"}"#)
            .create_async()
            .await;
        assert!(matches!(
            db.reserve_derivation_index("p2pk", 0).await,
            Err(DatabaseError::AmountOverflow)
        ));
        exhausted.assert_async().await;
        assert!(matches!(
            db.reserve_derivation_index("p2pk", u32::MAX).await,
            Err(DatabaseError::AmountOverflow)
        ));
    }

    #[tokio::test]
    async fn advance_keyset_counter_uses_atomic_rpc() {
        let mut server = mockito::Server::new_async().await;
        let db =
            SupabaseWalletDatabase::new(Url::parse(&server.url()).unwrap(), "anon-key".to_owned())
                .await
                .unwrap();
        let keyset_id: Id = "009a1f293253e41e".parse().unwrap();
        let success = server
            .mock("POST", "/rest/v1/rpc/advance_keyset_counter")
            .match_header("authorization", "Bearer anon-key")
            .match_body(Matcher::Json(serde_json::json!({
                "p_keyset_id": keyset_id.to_string(),
                "p_minimum_counter": 70
            })))
            .with_status(200)
            .with_body("70")
            .create_async()
            .await;
        assert_eq!(db.advance_keyset_counter(&keyset_id, 70).await.unwrap(), 70);
        success.assert_async().await;
    }

    #[test]
    fn schema_sql_tracks_required_schema_version() {
        let schema_sql = SupabaseWalletDatabase::get_schema_sql();
        let versions = extract_schema_versions(&schema_sql);

        assert!(
            !versions.is_empty(),
            "embedded schema should expose a schema version"
        );
        assert!(schema_sql.contains("CREATE TABLE IF NOT EXISTS schema_info"));
        assert!(schema_sql.contains("CREATE TABLE IF NOT EXISTS p2pk_signing_key"));
        assert!(schema_sql.contains("CREATE TABLE IF NOT EXISTS wallet_encryption_metadata"));
        assert!(schema_sql.contains("CREATE TABLE IF NOT EXISTS derivation_counter"));
        assert!(schema_sql.contains("CREATE OR REPLACE FUNCTION increment_derivation_counter"));
        assert!(schema_sql.contains("CREATE OR REPLACE FUNCTION public.reserve_derivation_index"));
        assert!(schema_sql.contains("CREATE OR REPLACE FUNCTION public.advance_keyset_counter"));
        assert!(schema_sql
            .contains("ALTER TABLE proof ADD COLUMN IF NOT EXISTS derivation_index INTEGER"));
        assert!(schema_sql.contains("ALTER TABLE proof ADD COLUMN IF NOT EXISTS p2pk_e TEXT"));
        assert!(schema_sql.contains(
            "derivation_index = COALESCE(\n                EXCLUDED.derivation_index,\n                existing.derivation_index"
        ));
        assert_eq!(
            versions.last().copied(),
            Some(SupabaseWalletDatabase::REQUIRED_SCHEMA_VERSION)
        );
        assert_eq!(
            versions.iter().max().copied(),
            Some(SupabaseWalletDatabase::REQUIRED_SCHEMA_VERSION)
        );
    }

    #[test]
    fn proof_update_function_has_a_dedicated_migration() {
        let (_, _, sql) = migrations::MIGRATIONS
            .iter()
            .find(|(_, name, _)| *name == "20260811000002_fn_update_proofs_atomic.sql")
            .expect("proof update function migration should be embedded");

        assert!(sql.contains("CREATE OR REPLACE FUNCTION update_proofs_atomic"));
        assert!(sql.contains("SET search_path = ''"));
        assert!(sql.contains("INSERT INTO public.proof AS existing"));
        assert!(!sql.contains("ALTER TABLE"));
        assert!(!sql.contains("schema_info"));
        assert!(sql.contains("used_by_operation"));
        assert!(sql.contains("created_by_operation"));
        assert!(sql.contains("p2pk_e"));
        assert!(sql.contains("derivation_index"));
    }

    #[tokio::test]
    async fn schema_compatibility_uses_api_key_without_jwt() {
        let mut server = mockito::Server::new_async().await;
        let required_version = SupabaseWalletDatabase::REQUIRED_SCHEMA_VERSION.to_string();
        let mock = server
            .mock("GET", "/rest/v1/schema_info")
            .match_query(schema_info_query())
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer anon-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(r#"[{{"value":"{required_version}"}}]"#))
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");

        db.check_schema_compatibility()
            .await
            .expect("required schema version should pass");

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn schema_compatibility_reports_outdated_schema() {
        let mut server = mockito::Server::new_async().await;
        let found_version = SupabaseWalletDatabase::REQUIRED_SCHEMA_VERSION - 1;
        let mock = server
            .mock("GET", "/rest/v1/schema_info")
            .match_query(schema_info_query())
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer anon-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(r#"[{{"value":"{found_version}"}}]"#))
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");

        let error = db
            .check_schema_compatibility()
            .await
            .expect_err("outdated schema should fail");

        match error {
            Error::SchemaMismatch { required, found } => {
                assert_eq!(required, SupabaseWalletDatabase::REQUIRED_SCHEMA_VERSION);
                assert_eq!(found, found_version);
            }
            other => panic!("expected schema mismatch error, got {other:?}"),
        }

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn schema_compatibility_reports_missing_schema_info() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/rest/v1/schema_info")
            .match_query(schema_info_query())
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer anon-key")
            .with_status(404)
            .with_body(r#"{"message":"relation \"schema_info\" does not exist"}"#)
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");

        let error = db
            .check_schema_compatibility()
            .await
            .expect_err("missing schema_info should fail");

        match error {
            Error::SchemaNotInitialized => {}
            other => panic!("expected schema not initialized error, got {other:?}"),
        }

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn call_rpc_uses_jwt_token_and_serializes_json_body() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/rest/v1/rpc/update_proofs_atomic")
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer jwt-token")
            .match_header("content-type", "application/json")
            .match_body(Matcher::Json(json!({ "proofs": [] })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"updated":1}"#)
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");
        db.set_jwt_token(Some("jwt-token".to_string())).await;

        let response = db
            .call_rpc("update_proofs_atomic", r#"{"proofs":[]}"#)
            .await
            .expect("RPC request should succeed");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response)
                .expect("RPC response should be JSON"),
            json!({ "updated": 1 })
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn call_rpc_encodes_function_name_path_segments() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock(
                "POST",
                "/rest/v1/rpc/..%2F..%2F..%2Fauth%2Fv1%2Fadmin%2Fusers",
            )
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer jwt-token")
            .match_header("content-type", "application/json")
            .match_body(Matcher::Json(json!({})))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"ok":true}"#)
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");
        db.set_jwt_token(Some("jwt-token".to_string())).await;

        let response = db
            .call_rpc("../../../auth/v1/admin/users", "{}")
            .await
            .expect("RPC request should succeed");

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&response)
                .expect("RPC response should be JSON"),
            json!({ "ok": true })
        );
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn schema_compatibility_refreshes_expiring_supabase_tokens() {
        let mut server = mockito::Server::new_async().await;
        let refreshed_token = "fresh-access-token";
        let refreshed_auth_header = format!("Bearer {refreshed_token}");
        let required_version = SupabaseWalletDatabase::REQUIRED_SCHEMA_VERSION.to_string();

        let refresh_mock = server
            .mock("POST", "/auth/v1/token")
            .match_query(Matcher::UrlEncoded(
                "grant_type".to_string(),
                "refresh_token".to_string(),
            ))
            .match_header("apikey", "anon-key")
            .match_header("content-type", "application/json")
            .match_body(Matcher::Json(json!({ "refresh_token": "refresh-token" })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"{{"access_token":"{refreshed_token}","refresh_token":"rotated-refresh-token","expires_in":3600}}"#
            ))
            .create_async()
            .await;

        let schema_mock = server
            .mock("GET", "/rest/v1/schema_info")
            .match_query(schema_info_query())
            .match_header("apikey", "anon-key")
            .match_header("authorization", refreshed_auth_header.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(r#"[{{"value":"{required_version}"}}]"#))
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::with_supabase_auth(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");
        db.set_refresh_token(Some("refresh-token".to_string()))
            .await;
        db.set_jwt_token(Some(jwt_with_expiry(unix_now().saturating_sub(1))))
            .await;

        db.check_schema_compatibility()
            .await
            .expect("token refresh should make schema check succeed");

        assert_eq!(db.get_jwt_token().await.as_deref(), Some(refreshed_token));
        refresh_mock.assert_async().await;
        schema_mock.assert_async().await;
    }

    #[test]
    fn encryption_key_derivation_uses_scrypt_metadata() {
        use bitcoin::hashes::{sha256, Hash};

        let metadata = EncryptionMetadataTable {
            version: ENCRYPTION_METADATA_VERSION,
            kdf: ENCRYPTION_KDF.to_string(),
            salt: "000102030405060708090a0b0c0d0e0f".to_string(),
            scrypt_log_n: SCRYPT_LOG_N as i64,
            scrypt_r: SCRYPT_R as i64,
            scrypt_p: SCRYPT_P as i64,
            _extra: Default::default(),
        };
        let key = SupabaseWalletDatabase::derive_encryption_key("password", &metadata)
            .expect("scrypt key derivation should succeed");
        let raw_sha = sha256::Hash::hash(b"password");

        assert_ne!(key.as_slice(), &raw_sha.as_byte_array()[..]);
    }

    #[tokio::test]
    async fn set_encryption_password_creates_metadata_and_sets_key() {
        use bitcoin::hashes::{sha256, Hash};

        let mut server = mockito::Server::new_async().await;
        let get_mock = server
            .mock("GET", "/rest/v1/wallet_encryption_metadata")
            .match_query(encryption_metadata_query())
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer anon-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("[]")
            .create_async()
            .await;
        let insert_mock = server
            .mock("POST", "/rest/v1/wallet_encryption_metadata")
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer anon-key")
            .match_header("prefer", "missing=default")
            .with_status(201)
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");

        db.set_encryption_password("password")
            .await
            .expect("encryption password should be set");

        let guard = db.encryption_key.read().await;
        let key = guard.as_ref().expect("encryption key should be set");
        let raw_sha = sha256::Hash::hash(b"password");
        assert_ne!(key.as_slice(), &raw_sha.as_byte_array()[..]);

        get_mock.assert_async().await;
        insert_mock.assert_async().await;
    }

    #[tokio::test]
    async fn set_encryption_password_reuses_existing_metadata() {
        let mut server = mockito::Server::new_async().await;
        let salt = "000102030405060708090a0b0c0d0e0f";
        let get_mock = server
            .mock("GET", "/rest/v1/wallet_encryption_metadata")
            .match_query(encryption_metadata_query())
            .match_header("apikey", "anon-key")
            .match_header("authorization", "Bearer anon-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(format!(
                r#"[{{"version":1,"kdf":"scrypt","salt":"{salt}","scrypt_log_n":15,"scrypt_r":8,"scrypt_p":1}}]"#
            ))
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_string(),
        )
        .await
        .expect("database should initialize");

        db.set_encryption_password("password")
            .await
            .expect("encryption password should be set");

        let metadata = EncryptionMetadataTable {
            version: ENCRYPTION_METADATA_VERSION,
            kdf: ENCRYPTION_KDF.to_string(),
            salt: salt.to_string(),
            scrypt_log_n: SCRYPT_LOG_N as i64,
            scrypt_r: SCRYPT_R as i64,
            scrypt_p: SCRYPT_P as i64,
            _extra: Default::default(),
        };
        let expected = SupabaseWalletDatabase::derive_encryption_key("password", &metadata)
            .expect("scrypt key derivation should succeed");

        let guard = db.encryption_key.read().await;
        let key = guard.as_ref().expect("encryption key should be set");
        assert_eq!(key.as_slice(), expected.as_slice());

        get_mock.assert_async().await;
    }

    fn make_test_proof_info(
        secret: &str,
        state: State,
        spending_condition: Option<SpendingConditions>,
        derivation_index: Option<u32>,
    ) -> ProofInfo {
        let proof = cdk_common::Proof::new(
            cdk_common::Amount::from(10),
            Id::from_str("009a1f293253e41e").expect("valid keyset id"),
            Secret::new(secret),
            cdk_common::SecretKey::generate().public_key(),
        );
        let mint_url = MintUrl::from_str("https://mint.example.com").expect("valid mint url");
        let mut info = ProofInfo::new(proof, mint_url, state, CurrencyUnit::Sat)
            .expect("proof info should build");
        info.spending_condition = spending_condition;
        info.derivation_index = derivation_index;
        info
    }

    #[tokio::test]
    async fn get_proofs_filters_state_and_spending_conditions() {
        let mut server = mockito::Server::new_async().await;
        let cond1 =
            SpendingConditions::new_p2pk(cdk_common::SecretKey::generate().public_key(), None);
        let unconditioned =
            make_test_proof_info("secret-unconditioned", State::Unspent, None, None);
        let conditioned = make_test_proof_info(
            "secret-conditioned",
            State::Unspent,
            Some(cond1.clone()),
            None,
        );

        let body = serde_json::to_string(&vec![
            ProofTable::try_from(unconditioned.clone()).expect("proof table should serialize"),
            ProofTable::try_from(conditioned.clone()).expect("proof table should serialize"),
        ])
        .expect("proof list should serialize");

        let mock = server
            .mock("GET", "/rest/v1/proof")
            .match_query(Matcher::UrlEncoded("select".to_owned(), "*".to_owned()))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .expect(3)
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_owned(),
        )
        .await
        .expect("database should initialize");

        // Empty `state` short-circuits without hitting PostgREST (mock only accepts 3 calls below).
        assert!(db
            .get_proofs(None, None, Some(vec![]), None)
            .await
            .expect("empty state filter should succeed")
            .is_empty());

        // `Some(vec![])` selects only unconditioned proofs.
        let unconditioned_only = db
            .get_proofs(None, None, None, Some(vec![]))
            .await
            .expect("get_proofs should succeed");
        assert_eq!(unconditioned_only.len(), 1);
        assert_eq!(unconditioned_only[0].y, unconditioned.y);

        // `Some(vec![cond1])` selects only matching conditioned proofs.
        let conditioned_only = db
            .get_proofs(None, None, None, Some(vec![cond1]))
            .await
            .expect("get_proofs should succeed");
        assert_eq!(conditioned_only.len(), 1);
        assert_eq!(conditioned_only[0].y, conditioned.y);

        // `None` selects both unconditioned and conditioned proofs.
        let all = db
            .get_proofs(None, None, None, None)
            .await
            .expect("get_proofs should succeed");
        assert_eq!(all.len(), 2);

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn update_proofs_dedupes_duplicate_y_before_rpc() {
        let mut server = mockito::Server::new_async().await;
        let captured = Arc::new(std::sync::Mutex::new(None::<serde_json::Value>));
        let captured_clone = Arc::clone(&captured);

        let rpc_mock = server
            .mock("POST", "/rest/v1/rpc/update_proofs_atomic")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body_from_request(move |req| {
                let body = req.body().expect("request body should be readable");
                let parsed: serde_json::Value =
                    serde_json::from_slice(body).expect("RPC body should be valid JSON");
                *captured_clone.lock().expect("mutex not poisoned") = Some(parsed);
                br#"{"added":5,"removed":0}"#.to_vec()
            })
            .create_async()
            .await;

        let db = SupabaseWalletDatabase::new(
            Url::parse(&server.url()).expect("mock server URL should parse"),
            "anon-key".to_owned(),
        )
        .await
        .expect("database should initialize");
        *db.encryption_key.write().await = Some(Key::<Aes256Gcm>::from([7u8; 32]));

        let clone_with = |base: &ProofInfo, state: State, idx: Option<u32>| {
            let mut p = base.clone();
            p.state = state;
            p.derivation_index = idx;
            p
        };

        let dup1 = make_test_proof_info("dup-1", State::Unspent, None, Some(5));
        let dup2 = make_test_proof_info("dup-2", State::Unspent, None, Some(1));
        let dup3 = make_test_proof_info("dup-3", State::Pending, None, None);
        let dup4 = make_test_proof_info("dup-4", State::Unspent, None, Some(3));
        let unique = make_test_proof_info("unique", State::Unspent, None, Some(12));

        db.update_proofs(
            vec![
                dup1.clone(),
                clone_with(&dup1, State::Pending, None),
                dup2.clone(),
                clone_with(&dup2, State::Reserved, Some(9)),
                clone_with(&dup2, State::Spent, None),
                dup3.clone(),
                clone_with(&dup3, State::Spent, None),
                dup4.clone(),
                clone_with(&dup4, State::Pending, Some(8)),
                unique.clone(),
            ],
            vec![],
        )
        .await
        .expect("update_proofs should succeed");

        rpc_mock.assert_async().await;

        let payload = captured
            .lock()
            .expect("mutex not poisoned")
            .take()
            .expect("RPC payload should be captured");
        let proofs = payload["p_proofs_to_add"]
            .as_array()
            .expect("p_proofs_to_add should be an array");
        assert_eq!(proofs.len(), 5);

        let by_y: HashMap<&str, &serde_json::Value> = proofs
            .iter()
            .map(|p| (p["y"].as_str().expect("y string"), p))
            .collect();

        for (proof, expected_state, expected_idx) in [
            (&dup1, State::Pending, json!(5)),
            (&dup2, State::Spent, json!(9)),
            (&dup3, State::Spent, json!(null)),
            (&dup4, State::Pending, json!(8)),
            (&unique, State::Unspent, json!(12)),
        ] {
            let y_hex = hex::encode(proof.y.to_bytes());
            let row = by_y[y_hex.as_str()];
            assert_eq!(row["state"], json!(expected_state.to_string()));
            assert_eq!(row["derivation_index"], expected_idx);
        }
    }

    // -------------------------------------------------------------------------
    // Integration tests against a live (or local) Supabase instance.
    //
    // These tests are gated behind the `integration-tests` feature and the
    // environment variables:
    //   SUPABASE_URL       – e.g. http://localhost:54321 or https://<ref>.supabase.co
    //   SUPABASE_ANON_KEY  – the project's `anon` / publishable API key
    //
    // Each test signs up a fresh, unique user so that Row-Level Security
    // guarantees complete data isolation between concurrent test runs.
    // The test_id string passed to `provide_db` is used as a per-test
    // password for client-side AES-256-GCM encryption of proof secrets.
    //
    // To run locally against the Supabase CLI:
    //   supabase start                       # starts PostgREST + GoTrue + Postgres
    //   export SUPABASE_URL=http://localhost:54321
    //   export SUPABASE_ANON_KEY=$(supabase status --output json | jq -r '.ANON_KEY')
    //   # Apply migrations once:
    //   supabase db push   OR   run get_schema_sql() output in the SQL editor
    //   cargo test -p cdk-supabase
    // -------------------------------------------------------------------------

    /// Build a fresh `SupabaseWalletDatabase` for one test run.
    ///
    /// * Signs up a brand-new Supabase Auth user whose email is derived from
    ///   `test_id`, ensuring RLS-based data isolation from all other tests.
    /// * Sets an AES-256-GCM encryption password equal to `test_id` so every
    ///   test uses a distinct key.
    /// * If the required environment variables are absent the function panics
    ///   with a clear message – the `wallet_db_test!` expansion will then
    ///   report the test as failed, which is intentional: the CI job that
    ///   enables this job *must* supply the credentials.
    #[cfg(feature = "integration-tests")]
    pub async fn provide_db(test_id: String) -> SupabaseWalletDatabase {
        let url_str = std::env::var("SUPABASE_URL")
            .expect("SUPABASE_URL must be set to run Supabase integration tests");
        let anon_key = std::env::var("SUPABASE_ANON_KEY")
            .expect("SUPABASE_ANON_KEY must be set to run Supabase integration tests");

        let url = Url::parse(&url_str).expect("SUPABASE_URL is not a valid URL");

        // Use a hash of the test_id as a short, filesystem-safe identifier.
        // Supabase email addresses must be ≤ 254 chars; UUIDs are safe here.
        let email_id = {
            use bitcoin::hashes::{sha256, Hash};
            let hash = sha256::Hash::hash(test_id.as_bytes());
            hex::encode(&hash.as_byte_array()[..8]) // 16 hex chars
        };
        let email = format!("cdk-test-{}@example.com", email_id);
        // Use a fixed-length password derived from the test id.
        let password = {
            use bitcoin::hashes::{sha256, Hash};
            let hash = sha256::Hash::hash(test_id.as_bytes());
            hex::encode(hash.as_byte_array()) // 64 hex chars, always valid
        };

        let db = SupabaseWalletDatabase::with_supabase_auth(url, anon_key)
            .await
            .expect("failed to create SupabaseWalletDatabase");

        // Sign up a fresh user. Ignore "already registered" errors that can
        // occur if a previous test run with the same hash left the user behind.
        let auth_result = db.signup(&email, &password).await;
        match auth_result {
            Ok(_) => {}
            Err(Error::Supabase(msg)) if msg.contains("already registered") => {
                // Re-use the existing user by signing in instead.
                db.signin(&email, &password)
                    .await
                    .expect("failed to sign in with existing test user");
            }
            Err(e) => panic!("Supabase signup failed: {e}"),
        }

        // Each test encrypts its proof secrets with a unique key.
        db.set_encryption_password(&test_id)
            .await
            .expect("failed to set Supabase wallet encryption password");

        db
    }

    #[cfg(feature = "integration-tests")]
    cdk_common::wallet_db_test!(provide_db);
}
