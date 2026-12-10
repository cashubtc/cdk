//! PostgreSQL's committed mint state feed.

use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use cdk_common::database::mint::{MintStateChange, MintStateChanges};
use cdk_common::database::Error;
use cdk_common::Amount;
use cdk_sql_common::pool::DatabaseConfig;
use futures_util::stream;
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{AsyncMessage, Socket};

use super::{PgConfig, SslMode};

/// How long the notification session may stay quiet before it is probed.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// How long a probe may take before the session counts as dead.
const PING_TIMEOUT: Duration = Duration::from_secs(10);

type Ping = Pin<Box<dyn Future<Output = Result<(), tokio_postgres::Error>> + Send>>;

pub(super) async fn subscribe(config: &PgConfig) -> Result<MintStateChanges, Error> {
    let (connection_config, tls) = config.driver_config()?;
    let schema = config.schema.as_deref();
    let connect = async {
        match tls {
            SslMode::NoTls(tls) => listen(&connection_config, tls, schema).await,
            SslMode::NativeTls(tls) => listen(&connection_config, tls, schema).await,
        }
    };
    tokio::time::timeout(config.default_timeout(), connect)
        .await
        .map_err(|err| Error::Database(Box::new(err)))?
}

async fn listen<T>(
    connection_config: &tokio_postgres::Config,
    tls: T,
    schema: Option<&str>,
) -> Result<MintStateChanges, Error>
where
    T: MakeTlsConnect<Socket> + 'static,
    T::Stream: Send + 'static,
{
    let (client, mut connection) = connection_config.connect(tls).await.map_err(db_error)?;
    {
        let setup = async {
            let channel: String = client
                .query_one(
                    "SELECT 'cdk_mint_' || pg_catalog.md5(COALESCE($1::text, current_schema()))",
                    &[&schema],
                )
                .await
                .map_err(db_error)?
                .try_get(0)
                .map_err(db_error)?;
            if channel.len() != 41
                || !channel
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(Error::Internal(
                    "Invalid PostgreSQL mint notification channel".to_string(),
                ));
            }
            client
                .batch_execute(&format!("LISTEN {channel}"))
                .await
                .map_err(db_error)
        };
        tokio::pin!(setup);
        loop {
            tokio::select! {
                result = &mut setup => {
                    result?;
                    break;
                }
                message = poll_fn(|cx| connection.poll_message(cx)) => match message {
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(db_error(err)),
                    None => return Err(Error::Internal("PostgreSQL notification connection closed".to_string())),
                }
            }
        }
    }

    // The feed owns its dedicated session. Dropping it closes the session
    // without leaving a connection driver or an unbounded queue behind.
    //
    // A LISTEN session only reads, so a server or network path that vanishes
    // without resetting the connection would leave it waiting for hours. The
    // feed therefore probes the session whenever it has been quiet, and ends
    // with an error if a probe does not answer in time.
    let client = Arc::new(client);
    let state = (client, connection, None::<Ping>);
    Ok(Box::pin(stream::unfold(
        state,
        |(client, mut connection, mut ping)| async move {
            loop {
                let probe = async {
                    match ping.as_mut() {
                        Some(ping) => tokio::time::timeout(PING_TIMEOUT, ping).await,
                        None => {
                            tokio::time::sleep(PING_INTERVAL).await;
                            Ok(Ok(()))
                        }
                    }
                };
                tokio::select! {
                    message = poll_fn(|cx| connection.poll_message(cx)) => {
                        let item = match message? {
                            Ok(AsyncMessage::Notification(notification)) => {
                                decode(notification.payload())
                            }
                            Ok(_) => continue,
                            Err(err) => Err(db_error(err)),
                        };
                        return Some((item, (client, connection, ping)));
                    }
                    result = probe => match (ping.take(), result) {
                        // Quiet for a full interval: start a probe.
                        (None, _) => {
                            let client = client.clone();
                            ping = Some(Box::pin(async move {
                                client.simple_query("").await.map(|_| ())
                            }));
                        }
                        (Some(_), Ok(Ok(()))) => {}
                        (Some(_), Ok(Err(err))) => {
                            return Some((Err(db_error(err)), (client, connection, None)));
                        }
                        (Some(_), Err(_)) => {
                            let err = Error::Internal(
                                "PostgreSQL notification connection stopped responding"
                                    .to_string(),
                            );
                            return Some((Err(err), (client, connection, None)));
                        }
                    },
                }
            }
        },
    )))
}

fn db_error(error: tokio_postgres::Error) -> Error {
    Error::Database(Box::new(error))
}

fn invalid_notification() -> Error {
    Error::Internal("Invalid PostgreSQL mint notification".to_string())
}

fn next_field<T>(fields: &mut std::str::Split<'_, char>) -> Result<T, Error>
where
    T: FromStr,
{
    fields
        .next()
        .ok_or_else(invalid_notification)?
        .parse()
        .map_err(|_| invalid_notification())
}

fn decode(payload: &str) -> Result<MintStateChange, Error> {
    let mut fields = payload.split(':');
    let change = match fields.next() {
        Some("proof") => MintStateChange::Proof(next_field(&mut fields)?, next_field(&mut fields)?),
        Some("mint") => MintStateChange::MintQuote(
            next_field(&mut fields)?,
            Amount::from(next_field::<u64>(&mut fields)?),
            Amount::from(next_field::<u64>(&mut fields)?),
        ),
        Some("melt") => {
            MintStateChange::MeltQuote(next_field(&mut fields)?, next_field(&mut fields)?)
        }
        _ => return Err(invalid_notification()),
    };
    if fields.next().is_some() {
        return Err(invalid_notification());
    }
    Ok(change)
}
