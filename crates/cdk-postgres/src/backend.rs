//! Deadpool-backed [`SqlBackend`] for PostgreSQL.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::Error;
use cdk_sql_common::database::SqlBackend;
use deadpool_postgres::{
    Hook, HookError, Manager, ManagerConfig, Pool, PoolError, RecyclingMethod, Runtime, Timeouts,
};
use tokio::sync::RwLock;
use tokio_postgres::Client;

use super::config::ConfigError;
use super::connection::{PostgresConnection, PostgresTransaction};
use super::{PgConfig, SslMode};

pub(crate) fn database_error<E>(error: E) -> Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    Error::Database(Box::new(error))
}

/// Quotes a schema name so the server selects the name as configured, and never a
/// case-folded form of it.
fn quoted_schema(schema: &str) -> Arc<str> {
    format!("\"{}\"", schema.replace('"', "\"\"")).into()
}

/// The schema a new connection selects, and the name earlier releases used for it.
#[derive(Debug, Clone)]
struct SchemaSetup {
    identifier: Arc<str>,
    legacy_schema: Option<String>,
}

impl SchemaSetup {
    /// Prepare a new connection: refuse a legacy schema, create the configured
    /// one if missing, and select it for the whole session.
    async fn apply(&self, client: &mut Client) -> Result<(), HookError> {
        if let Some(legacy_schema) = self.legacy_schema.as_deref() {
            // Never start against a new, empty schema while existing data
            // remains under the name earlier releases used.
            let exists: bool = client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
                    &[&legacy_schema],
                )
                .await
                .map_err(HookError::Backend)?
                .get(0);
            if exists {
                return Err(HookError::message(ConfigError::LegacySchema.to_string()));
            }
        }
        let missing: bool = client
            .query_one(
                "SELECT pg_catalog.to_regnamespace($1::text) IS NULL",
                &[&self.identifier.as_ref()],
            )
            .await
            .map_err(HookError::Backend)?
            .get(0);
        if missing {
            // Concurrent `CREATE SCHEMA IF NOT EXISTS` can still fail on the
            // catalog's unique index, so processes starting together on a new
            // schema create it one at a time.
            let tx = client.transaction().await.map_err(HookError::Backend)?;
            tx.execute(
                "SELECT pg_catalog.pg_advisory_xact_lock(\
                 pg_catalog.hashtextextended('cdk:schema:' || $1::text, 0))",
                &[&self.identifier.as_ref()],
            )
            .await
            .map_err(HookError::Backend)?;
            tx.batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS {}", self.identifier))
                .await
                .map_err(HookError::Backend)?;
            tx.commit().await.map_err(HookError::Backend)?;
        }
        client
            .batch_execute(&format!("SET search_path TO {}", self.identifier))
            .await
            .map_err(HookError::Backend)
    }
}

/// PostgreSQL backend that delegates connection pooling to Deadpool.
///
/// Each new connection selects the configured schema once, for its whole
/// session, before Deadpool hands it out.
#[derive(Clone)]
pub struct PostgresBackend {
    pool: Pool,
    config: PgConfig,
    connection_timeout: Duration,
    /// Quoted identifier of the schema the post-create hook selects, so a checkout
    /// can select it again after the server loses the session that held it.
    schema: Option<Arc<str>>,
    // Read guards cover in-flight acquisitions, checked-out leases, and async
    // rollback cleanup. `close` takes the write guard before draining idle
    // connections from Deadpool.
    lifecycle: Arc<RwLock<()>>,
}

impl fmt::Debug for PostgresBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresBackend")
            .field("config", &self.config)
            .field("status", &self.pool.status())
            .finish()
    }
}

impl PostgresBackend {
    #[cfg(test)]
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }
}

#[async_trait::async_trait]
impl SqlBackend for PostgresBackend {
    type Config = PgConfig;
    type Connection = PostgresConnection;
    type Transaction = PostgresTransaction;

    fn new(config: Self::Config) -> Result<Self, Error> {
        let max_connections = config.max_connections()?;
        let connection_timeout = config.connection_timeout()?;
        let (driver, tls) = config.driver_config()?;
        // `Fast` only checks that the connection is still open, like the pool
        // this replaces. `Clean` must not be used: `DISCARD ALL` would reset
        // the session's `search_path`.
        let manager_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let manager = match tls {
            SslMode::NoTls(tls) => Manager::from_config(driver, tls, manager_config),
            SslMode::NativeTls(tls) => Manager::from_config(driver, tls, manager_config),
        };
        let mut builder = Pool::builder(manager)
            .max_size(max_connections)
            .runtime(Runtime::Tokio1)
            .timeouts(Timeouts {
                wait: Some(connection_timeout),
                create: Some(connection_timeout),
                recycle: Some(connection_timeout),
            });
        let schema = config.schema.as_deref().map(quoted_schema);
        if let Some(identifier) = schema.clone() {
            let setup = SchemaSetup {
                identifier,
                legacy_schema: config.legacy_schema.clone(),
            };
            builder = builder.post_create(Hook::async_fn(move |client, _| {
                let setup = setup.clone();
                Box::pin(async move {
                    tokio::time::timeout(connection_timeout, setup.apply(client))
                        .await
                        .unwrap_or_else(|_| {
                            Err(HookError::message(
                                "Timeout occurred while configuring PostgreSQL schema",
                            ))
                        })
                })
            }));
        }
        let pool = builder.build().map_err(database_error)?;
        Ok(Self {
            pool,
            config,
            connection_timeout,
            schema,
            lifecycle: Arc::new(RwLock::new(())),
        })
    }

    async fn acquire(&self) -> Result<Self::Connection, Error> {
        if self.pool.is_closed() {
            return Err(database_error(PoolError::Closed));
        }
        let lifecycle = self.lifecycle.clone().read_owned().await;
        if self.pool.is_closed() {
            return Err(database_error(PoolError::Closed));
        }
        let object = self.pool.get().await.map_err(|error| match error {
            // Report the hook's own error, as the previous pool did.
            PoolError::PostCreateHook(error) => database_error(error),
            error => database_error(error),
        })?;
        if self.pool.is_closed() {
            drop(object);
            return Err(database_error(PoolError::Closed));
        }
        Ok(PostgresConnection::new(
            object,
            self.connection_timeout,
            self.schema.clone(),
            lifecycle,
        ))
    }

    async fn close(&self) -> Result<(), Error> {
        self.pool.close();
        let _closed = self.lifecycle.write().await;
        // Drain any idle connections that `Pool::close` could not remove while
        // a permit was held by a returning or cancelled borrower.
        self.pool.retain(|_, _| false);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
