use std::time::Duration;

use cdk_sql_common::database::SqlBackend;
use futures_util::poll;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::{PgConfig, PostgresBackend};

/// Complete the minimal PostgreSQL v3 startup handshake (`AuthenticationOk` +
/// `ReadyForQuery`) so `tokio_postgres::Config::connect` succeeds without a
/// live server.
async fn accept_startup(socket: &mut TcpStream) {
    let mut len_bytes = [0u8; 4];
    socket
        .read_exact(&mut len_bytes)
        .await
        .expect("startup len");
    let len = u32::from_be_bytes(len_bytes) as usize;
    let mut payload = vec![0u8; len.saturating_sub(4)];
    socket
        .read_exact(&mut payload)
        .await
        .expect("startup payload");
    // AuthenticationOk (R, len=8, code=0) + ReadyForQuery (Z, len=5, status='I')
    socket
        .write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 0, b'Z', 0, 0, 0, 5, b'I'])
        .await
        .expect("startup reply");
}

#[tokio::test]
async fn schema_setup_times_out_when_server_stalls_after_handshake() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        accept_startup(&mut socket).await;
        // Read the schema-setup query and stall without replying until the
        // client disconnects after the hook times out.
        let mut buf = [0u8; 256];
        let n = socket.read(&mut buf).await.expect("schema query");
        assert!(n > 0, "expected post_create schema query");
        while socket.read(&mut buf).await.unwrap_or(0) > 0 {}
    });

    let config = PgConfig::new(
        &format!("host=127.0.0.1 port={port} user=cdk dbname=cdk schema=stalled"),
        None,
        Some(1),
        Some(1),
    );
    let backend = PostgresBackend::new(config).expect("valid config");

    let error = timeout(Duration::from_secs(3), backend.acquire())
        .await
        .expect("acquire must not hang past connection_timeout")
        .expect_err("stalled schema setup must fail");
    assert!(
        error.to_string().contains("Timeout"),
        "expected timeout error, got: {error}"
    );
    assert_eq!(backend.pool().status().size, 0);

    timeout(Duration::from_secs(3), server)
        .await
        .expect("server observed disconnect")
        .expect("server task");
}

#[tokio::test]
async fn close_waits_for_in_flight_creation_and_rejects_its_checkout() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let port = listener.local_addr().expect("address").port();
    let (accepted_tx, accepted_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _ = accepted_tx.send(());
        let _ = release_rx.await;
        accept_startup(&mut socket).await;
        let mut buf = [0u8; 64];
        while socket.read(&mut buf).await.unwrap_or(0) > 0 {}
    });

    let config = PgConfig::new(
        &format!("host=127.0.0.1 port={port} user=cdk dbname=cdk"),
        None,
        Some(1),
        Some(5),
    );
    let backend = PostgresBackend::new(config).expect("valid config");

    let acquire_task = tokio::spawn({
        let backend = backend.clone();
        async move { backend.acquire().await }
    });
    timeout(Duration::from_secs(2), accepted_rx)
        .await
        .expect("server accepted connection")
        .expect("accepted signal");

    // `manager.create()` is suspended before Deadpool increments `slots.size`.
    assert_eq!(backend.pool().status().size, 0);
    let mut closing = Box::pin(backend.close());
    assert!(
        poll!(&mut closing).is_pending(),
        "close must wait for in-flight connection creation"
    );

    let _ = release_tx.send(());
    let acquire_result = timeout(Duration::from_secs(2), acquire_task)
        .await
        .expect("acquire finished")
        .expect("acquire task");
    assert!(
        acquire_result.is_err(),
        "acquire completing after close must be rejected"
    );

    timeout(Duration::from_secs(2), closing)
        .await
        .expect("close completed")
        .expect("close succeeds");
    assert_eq!(backend.pool().status().size, 0);

    timeout(Duration::from_secs(2), server)
        .await
        .expect("server observed disconnect")
        .expect("server task");
}

#[tokio::test(flavor = "current_thread")]
async fn close_drains_idle_connection_after_waiter_is_cancelled() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listen");
    let port = listener.local_addr().expect("address").port();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        accept_startup(&mut socket).await;
        let mut buf = [0u8; 64];
        while socket.read(&mut buf).await.unwrap_or(0) > 0 {}
    });

    let config = PgConfig::new(
        &format!("host=127.0.0.1 port={port} user=cdk dbname=cdk"),
        None,
        Some(1),
        Some(5),
    );
    let backend = PostgresBackend::new(config).expect("valid config");

    let conn = backend.acquire().await.expect("first checkout");
    let mut waiter = Box::pin(backend.acquire());
    assert!(poll!(&mut waiter).is_pending());

    // Returning `conn` puts it in Deadpool's idle queue and transfers the sole
    // permit directly to `waiter`, leaving `available_permits() == 0`.
    drop(conn);

    // `Pool::close()` cannot pop the idle connection while `waiter` holds the
    // permit; `close()` must still drain it once `waiter` is cancelled.
    let mut closing = Box::pin(backend.close());
    assert!(poll!(&mut closing).is_pending());

    drop(waiter);

    timeout(Duration::from_secs(2), closing)
        .await
        .expect("close must not hang on a stranded idle connection")
        .expect("close succeeds");
    assert_eq!(backend.pool().status().size, 0);
    assert!(backend.acquire().await.is_err());

    timeout(Duration::from_secs(2), server)
        .await
        .expect("server observed disconnect")
        .expect("server task");
}
