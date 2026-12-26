//! Deadpool manager for `sqlite-thin` connections.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use deadpool::managed::{self, Metrics, RecycleError, RecycleResult};
use sqlite_thin::{ffi, Connection, OptionalExtension, SqliteError};
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore};

use crate::sqlcipher_key::SqlcipherKey;

const BUSY_TIMEOUT_MS: u64 = 10_000;
const _: () = assert!(BUSY_TIMEOUT_MS > 0);

pub(crate) type Pool = managed::Pool<Manager>;
pub(crate) type Object = managed::Object<Manager>;
pub(crate) type PoolError = managed::PoolError<sqlite_thin::Error>;

/// Database target managed by [`Manager`].
///
/// An in-memory database lives inside a single connection, so once opened it
/// must never be silently reopened as a fresh empty database.
#[derive(Debug)]
enum Target {
    File(String),
    Memory { initialized: AtomicBool },
}

/// Failure to run a closure on a pooled SQLite connection.
#[derive(Debug, thiserror::Error)]
pub(crate) enum InteractError {
    /// The closure panicked.
    #[error("SQLite blocking operation panicked")]
    Panic,
    /// The closure did not run, or the connection is no longer usable.
    #[error("SQLite blocking operation was aborted")]
    Aborted,
}

/// Physical connections that are open or still closing, including detached ones.
#[derive(Debug, Default)]
struct OpenConnections {
    count: Mutex<usize>,
    closed: Notify,
    // SQLite checkpoints the WAL only when the last connection closes. Two that
    // close at once can each find the other still open and both skip it.
    closing: Mutex<()>,
}

impl OpenConnections {
    fn count(&self) -> std::sync::MutexGuard<'_, usize> {
        self.count.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until every connection has finished closing.
    async fn wait_closed(&self) {
        loop {
            let closed = self.closed.notified();
            tokio::pin!(closed);
            // Register before checking so a concurrent final close is not missed.
            closed.as_mut().enable();
            if *self.count() == 0 {
                return;
            }
            closed.await;
        }
    }
}

/// Counts one physical connection until dropped.
#[derive(Debug)]
struct OpenGuard(Arc<OpenConnections>);

impl OpenGuard {
    fn new(open: Arc<OpenConnections>) -> Self {
        let mut count = open.count();
        *count = count
            .checked_add(1)
            .expect("open connection count overflow");
        drop(count);
        Self(open)
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        let mut count = self.0.count();
        *count = count
            .checked_sub(1)
            .expect("open connection count underflow");
        if *count == 0 {
            self.0.closed.notify_waiters();
        }
    }
}

/// Closes the connection, waiting for any operation still using it.
#[derive(Debug)]
struct Closer {
    conn: Arc<Mutex<Option<Connection>>>,
    // Dropped after `Drop::drop` has closed the connection.
    open: OpenGuard,
}

impl Drop for Closer {
    fn drop(&mut self) {
        // Wait for a running operation first, so that it does not keep other
        // connections from closing.
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let closing = &self.open.0.closing;
        let _closing = closing.lock().unwrap_or_else(PoisonError::into_inner);
        drop(conn);
    }
}

/// Prefer the caller's runtime, as `tokio::task::spawn_blocking` would. The
/// runtime that opened the database is a fallback for callers outside Tokio,
/// such as a synchronous foreign caller dropping the last database handle.
fn blocking_runtime(fallback: &Handle) -> Handle {
    Handle::try_current().unwrap_or_else(|_| fallback.clone())
}

/// A pooled SQLite connection whose blocking work runs on Tokio's blocking pool.
#[derive(Debug)]
pub(crate) struct SqliteHandle {
    closer: Option<Closer>,
    runtime: Handle,
}

impl SqliteHandle {
    fn conn(&self) -> &Arc<Mutex<Option<Connection>>> {
        &self
            .closer
            .as_ref()
            .expect("handle owns its connection until drop")
            .conn
    }

    /// Run `operation` with exclusive access to the connection.
    ///
    /// Cancelling the returned future does not cancel a closure that has
    /// already been dispatched; it still runs to completion.
    pub(crate) async fn interact<F, R>(&self, operation: F) -> Result<R, InteractError>
    where
        F: FnOnce(&mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let conn = self.conn().clone();
        let span = tracing::Span::current();
        blocking_runtime(&self.runtime)
            .spawn_blocking(move || {
                let _span = span.enter();
                let mut conn = conn.lock().map_err(|_| InteractError::Aborted)?;
                let conn = conn.as_mut().ok_or(InteractError::Aborted)?;
                Ok(operation(conn))
            })
            .await
            .map_err(|error| {
                if error.is_panic() {
                    InteractError::Panic
                } else {
                    InteractError::Aborted
                }
            })?
    }

    /// A panicked operation leaves the connection in an unknown state.
    fn is_poisoned(&self) -> bool {
        self.conn().is_poisoned()
    }
}

impl Drop for SqliteHandle {
    fn drop(&mut self) {
        if let Some(closer) = self.closer.take() {
            // Closing can checkpoint the WAL, so keep it off async workers. If
            // the runtime has shut down, the closure is dropped and the
            // connection closes on this thread instead.
            drop(blocking_runtime(&self.runtime).spawn_blocking(move || drop(closer)));
        }
    }
}

/// Opens SQLite connections for a Deadpool pool.
#[derive(Debug)]
pub(crate) struct Manager {
    target: Target,
    password: Option<SqlcipherKey>,
    // Bounds the opens in progress. Cancelling a checkout frees its Deadpool
    // slot, but not the blocking work it has already queued.
    open_permits: Arc<Semaphore>,
    open: Arc<OpenConnections>,
}

impl Manager {
    pub(crate) fn new(
        path: Option<String>,
        password: Option<SqlcipherKey>,
        max_size: usize,
    ) -> Self {
        let target = match path {
            Some(path) => Target::File(path),
            None => Target::Memory {
                initialized: AtomicBool::new(false),
            },
        };
        Self {
            target,
            password,
            open_permits: Arc::new(Semaphore::new(max_size)),
            open: Arc::new(OpenConnections::default()),
        }
    }

    pub(crate) fn is_in_memory(&self) -> bool {
        matches!(self.target, Target::Memory { .. })
    }

    pub(crate) fn is_memory_initialized(&self) -> bool {
        match &self.target {
            Target::File(_) => false,
            Target::Memory { initialized } => initialized.load(Ordering::Acquire),
        }
    }

    /// Refuse new opens, including those waiting for a permit.
    pub(crate) fn refuse_opens(&self) {
        self.open_permits.close();
    }

    pub(crate) async fn wait_closed(&self) {
        self.open.wait_closed().await;
    }
}

fn open_connection(
    path: Option<&str>,
    password: Option<&SqlcipherKey>,
    open: OpenGuard,
) -> Result<Closer, sqlite_thin::Error> {
    let conn = if let Some(path) = path {
        // Check if parent directory exists before attempting to open database
        let path_buf = PathBuf::from(path);
        if let Some(parent) = path_buf.parent() {
            if !parent.to_str().unwrap_or_default().is_empty() && !parent.exists() {
                return Err(sqlite_thin::Error::InvalidPath(path_buf));
            }
        }
        Connection::open(path)?
    } else {
        Connection::open_in_memory()?
    };

    if let Some(password) = password {
        // SQLCipher confirms a key it applied with a single `ok` row.
        let accepted: Option<String> = conn
            .pragma_update_and_check(None, "key", password.as_str(), |row| row.get(0))
            .optional()?;
        let Some("ok") = accepted.as_deref() else {
            return Err(sqlite_thin::Error::SqliteFailure(
                SqliteError::new(ffi::SQLITE_ERROR),
                Some("SQLCipher did not accept the database key".to_owned()),
            ));
        };
    }

    conn.execute_batch(
        r#"
        pragma busy_timeout = 10000;
        pragma journal_mode = WAL;
        pragma synchronous = FULL;
        pragma temp_store = memory;
        pragma mmap_size = 5242880;
        pragma cache = shared;
        "#,
    )?;

    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;

    Ok(Closer {
        conn: Arc::new(Mutex::new(Some(conn))),
        open,
    })
}

impl managed::Manager for Manager {
    type Type = SqliteHandle;
    type Error = sqlite_thin::Error;

    async fn create(&self) -> Result<SqliteHandle, sqlite_thin::Error> {
        let runtime = Handle::try_current().map_err(|_| {
            sqlite_thin::Error::SqliteFailure(
                SqliteError::new(ffi::SQLITE_CANTOPEN),
                Some("SQLite operations require a Tokio runtime".to_owned()),
            )
        })?;

        let permit = self
            .open_permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                sqlite_thin::Error::SqliteFailure(
                    SqliteError::new(ffi::SQLITE_CANTOPEN),
                    Some("SQLite pool is closed".to_owned()),
                )
            })?;

        let path = match &self.target {
            Target::File(path) => Some(path.clone()),
            Target::Memory { initialized } => {
                if initialized.load(Ordering::Acquire) {
                    // Handing out a fresh, empty database would silently drop every
                    // previous write, so make all later operations fail instead.
                    tracing::error!(
                        "In-memory SQLite connection was discarded; its database is lost"
                    );
                    return Err(sqlite_thin::Error::SqliteFailure(
                        SqliteError::new(ffi::SQLITE_CANTOPEN),
                        Some(
                            "in-memory database was lost after its connection was discarded"
                                .to_owned(),
                        ),
                    ));
                }
                None
            }
        };

        let password = self.password.clone();
        // Count the connection before opening it, so a cancelled checkout
        // still waits for the open connection to close.
        let open = OpenGuard::new(self.open.clone());
        let (closer, _permit) = runtime
            .spawn_blocking(move || {
                // If the checkout was cancelled, Tokio drops this output, which
                // closes the connection before releasing the permit.
                open_connection(path.as_deref(), password.as_ref(), open)
                    .map(|closer| (closer, permit))
            })
            .await
            .map_err(|_| {
                sqlite_thin::Error::SqliteFailure(
                    SqliteError::new(ffi::SQLITE_CANTOPEN),
                    Some("SQLite open task failed".to_owned()),
                )
            })??;
        if let Target::Memory { initialized } = &self.target {
            let was_initialized = initialized.swap(true, Ordering::AcqRel);
            assert!(
                !was_initialized,
                "in-memory SQLite pool must not initialize more than once"
            );
        }
        Ok(SqliteHandle {
            closer: Some(closer),
            runtime,
        })
    }

    async fn recycle(
        &self,
        conn: &mut SqliteHandle,
        _: &Metrics,
    ) -> RecycleResult<sqlite_thin::Error> {
        // Local connections cannot drop like network sockets, so there is no
        // round trip to verify. Never yielding here also means a cancelled
        // checkout cannot discard the connection (and an in-memory database).
        if conn.is_poisoned() {
            return Err(RecycleError::message(
                "SQLite connection panicked during an operation",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
