//! Shutdown behavior of a single session, driven through the same `watch` signal
//! `listener::run` sends on SIGTERM/SIGINT: an idle session ends at once, a session in the middle
//! of an upload finishes it first.

mod common;

use std::net::Ipv4Addr;

use iot_ftp_upload_gateway::config::{
    BackendConfig, LimitsConfig, PassiveConfig, PortRange, TimeoutConfig,
};
use iot_ftp_upload_gateway::pasv::port_manager::PortManager;
use iot_ftp_upload_gateway::protocol::reply::parse_pasv_reply;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;

async fn spawn_session(
    backend: &common::MockBackend,
    port_range: PortRange,
    shutdown: watch::Receiver<bool>,
) -> (
    std::net::SocketAddr,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    common::spawn_session_with_shutdown(
        BackendConfig {
            host: backend.addr.ip().to_string(),
            port: backend.addr.port(),
            ..Default::default()
        },
        PassiveConfig {
            address: Ipv4Addr::LOCALHOST,
            port_range,
        },
        // Idle timeout stays at its 300s default, so a session that ends within the helper's
        // 5s wait did so because of the shutdown signal and not the idle timeout.
        TimeoutConfig::default(),
        LimitsConfig::default(),
        PortManager::new(port_range),
        shutdown,
    )
    .await
}

#[tokio::test]
async fn idle_session_is_closed_right_away_on_shutdown() {
    let backend = common::spawn_mock_backend().await;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (gateway_addr, task) = spawn_session(
        &backend,
        PortRange {
            start: 19970,
            end: 19974,
        },
        shutdown_rx,
    )
    .await;

    let mut conn = BufReader::new(TcpStream::connect(gateway_addr).await.unwrap());
    common::login(&mut conn).await;

    shutdown_tx.send_replace(true);

    let reply = common::read_reply(&mut conn).await;
    assert!(reply.starts_with("421"), "{reply}");
    let mut rest = String::new();
    assert_eq!(conn.read_line(&mut rest).await.unwrap(), 0, "{rest}");
    common::await_session(task).await.unwrap();
}

#[tokio::test]
async fn upload_in_progress_completes_before_the_session_closes() {
    let backend = common::spawn_mock_backend().await;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (gateway_addr, task) = spawn_session(
        &backend,
        PortRange {
            start: 19975,
            end: 19979,
        },
        shutdown_rx,
    )
    .await;

    let mut conn = BufReader::new(TcpStream::connect(gateway_addr).await.unwrap());
    common::login(&mut conn).await;

    conn.write_all(b"PASV\r\n").await.unwrap();
    let pasv_reply = common::read_reply(&mut conn).await;
    let (_, port) = parse_pasv_reply(&pasv_reply).unwrap();
    let mut data_conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    conn.write_all(b"STOR draining.txt\r\n").await.unwrap();
    let stor_reply = common::read_reply(&mut conn).await;
    assert!(stor_reply.starts_with("150"), "{stor_reply}");

    // The transfer is under way when the gateway is told to shut down.
    shutdown_tx.send_replace(true);
    data_conn.write_all(b"still being sent").await.unwrap();
    data_conn.shutdown().await.unwrap();

    let completion = common::read_reply(&mut conn).await;
    assert!(completion.starts_with("226"), "{completion}");
    let closing = common::read_reply(&mut conn).await;
    assert!(closing.starts_with("421"), "{closing}");
    common::await_session(task).await.unwrap();

    let uploads = backend.uploads.lock().unwrap();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].0, "draining.txt");
    assert_eq!(uploads[0].1, b"still being sent");
}
