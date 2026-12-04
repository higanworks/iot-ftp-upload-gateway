use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::anyhow;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::backend::connection::connect_from;
use crate::backend::tls::BackendStream;
use crate::config::BackendPassiveMode;
use crate::protocol::reply::{parse_epsv_reply, parse_pasv_reply};

/// Why opening a backend data connection failed. The distinction matters to the caller: only one
/// of the two leaves the backend control connection usable.
#[derive(Debug)]
pub enum DataConnectError {
    /// The backend control connection can no longer be trusted to be in step with our commands:
    /// the `PASV` reply never came, was cut off, or ran past the line limit. A reply that turns
    /// up late would be read as the answer to the *next* command, so the session must end.
    ControlConnection(anyhow::Error),
    /// The control connection is fine -- the reply was read in full -- but it was not a `PASV`
    /// address (a refusal such as `425`, say).
    UnusableReply(anyhow::Error),
    /// The control connection is fine and the reply gave an address, but connecting to it failed.
    ConnectFailed(anyhow::Error),
}

impl std::fmt::Display for DataConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DataConnectError::ControlConnection(err)
            | DataConnectError::UnusableReply(err)
            | DataConnectError::ConnectFailed(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for DataConnectError {}

impl DataConnectError {
    /// The underlying I/O error, if there is one -- used to judge whether a failed connect says
    /// something against the source address it was made from.
    pub fn io_error(&self) -> Option<&io::Error> {
        match self {
            DataConnectError::ControlConnection(err)
            | DataConnectError::UnusableReply(err)
            | DataConnectError::ConnectFailed(err) => err.root_cause().downcast_ref::<io::Error>(),
        }
    }
}

/// Limits applied while opening a backend data connection.
#[derive(Debug, Clone, Copy)]
pub struct DataConnectLimits {
    /// How long to wait for the backend's reply to `PASV`.
    pub reply_timeout: Duration,
    /// How long to wait for the TCP connection to the data port.
    pub connect_timeout: Duration,
    /// Longest `PASV` reply line accepted, so a backend that never sends a newline cannot make
    /// the gateway buffer without bound.
    pub max_line_bytes: usize,
    /// Connect to the control connection's address when the backend's `PASV` reply names
    /// `0.0.0.0` (`limits.backend_pasv_fallback_to_control_ip`).
    pub fallback_to_control_ip: bool,
    /// Whether to ask for the data port with `EPSV` (falling back to `PASV`) or `PASV` only.
    pub passive_mode: BackendPassiveMode,
}

/// The address to connect to for a data connection whose backend announced `announced`.
///
/// A backend that cannot work out its own address (vsftpd with `listen_ipv6=YES`, for one)
/// announces `0.0.0.0`, which would reach the gateway's own host. With `fallback`, the address of
/// the control connection is used instead, as most FTP clients do. An IPv6 or unknown control
/// address leaves the announced one as it is.
fn data_ip(announced: Ipv4Addr, control: Option<IpAddr>, fallback: bool) -> Ipv4Addr {
    match control {
        Some(IpAddr::V4(control)) if fallback && announced.is_unspecified() => control,
        _ => announced,
    }
}

/// Sends `command` on the backend's control connection and reads its one-line reply, bounded by
/// `limits`. Failures mean the control connection is out of step from here on.
async fn command_reply(
    backend_control: &mut BufReader<BackendStream>,
    command: &str,
    limits: DataConnectLimits,
) -> Result<String, DataConnectError> {
    let reply = tokio::time::timeout(limits.reply_timeout, async {
        backend_control
            .write_all(format!("{command}\r\n").as_bytes())
            .await?;
        let mut line = String::new();
        let bytes_read = (&mut *backend_control)
            .take(limits.max_line_bytes as u64)
            .read_line(&mut line)
            .await?;
        if bytes_read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "backend closed the control connection while opening a data connection",
            ));
        }
        if !line.ends_with('\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("backend's {command} reply exceeds the maximum line length"),
            ));
        }
        Ok(line)
    })
    .await;
    match reply {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(err)) => Err(DataConnectError::ControlConnection(
            anyhow::Error::new(err)
                .context(format!("reading the backend's {command} reply failed")),
        )),
        Err(_) => Err(DataConnectError::ControlConnection(anyhow::Error::new(
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for the backend's {command} reply"),
            ),
        ))),
    }
}

/// Asks the backend to open a passive data connection and connects to the address/port
/// it returns. The Gateway itself acts as an EPSV/PASV client toward the backend here.
///
/// With `local_ip`, the connection is made from that local address -- the same one the control
/// connection uses, since backends tie a data connection to its control connection's client IP.
///
/// Every wait is bounded by `limits`: a backend that stops answering must not be able to hold the
/// session (and the PASV port and source-address slot it has claimed) forever.
///
/// This only opens the TCP connection. With backend FTPS the TLS handshake on a data connection
/// cannot happen here: servers start it only once the transfer command (`STOR`) has been
/// received, so the caller performs it after forwarding `STOR` and getting the `150` reply.
pub async fn open_backend_data_connection(
    backend_control: &mut BufReader<BackendStream>,
    local_ip: Option<Ipv4Addr>,
    limits: DataConnectLimits,
) -> Result<TcpStream, DataConnectError> {
    let control_peer = backend_control.get_ref().peer_addr().ok();

    let mut command = match limits.passive_mode {
        BackendPassiveMode::Epsv => "EPSV",
        BackendPassiveMode::Pasv => "PASV",
    };
    let mut line = command_reply(backend_control, command, limits).await?;
    if command == "EPSV" && line.starts_with('5') {
        // A backend that does not know EPSV (or the network protocol) says so with a 5xx reply
        // and stays in step, so the control connection is still usable for PASV.
        tracing::debug!(reply = %line.trim_end(), "backend rejected EPSV; using PASV");
        command = "PASV";
        line = command_reply(backend_control, command, limits).await?;
    }

    let data_addr = if command == "EPSV" {
        let port = parse_epsv_reply(&line).ok_or_else(|| {
            DataConnectError::UnusableReply(anyhow!(
                "backend returned an unusable EPSV reply: {line:?}"
            ))
        })?;
        // The reply names no address: the data connection goes to the control connection's.
        let peer = control_peer.ok_or_else(|| {
            DataConnectError::UnusableReply(anyhow!(
                "cannot tell the backend's address to connect to its EPSV data port"
            ))
        })?;
        SocketAddr::new(peer.ip(), port)
    } else {
        let (announced_ip, port) = parse_pasv_reply(&line).ok_or_else(|| {
            DataConnectError::UnusableReply(anyhow!(
                "backend returned an unparsable PASV reply: {line:?}"
            ))
        })?;
        let ip = data_ip(
            announced_ip,
            control_peer.map(|peer| peer.ip()),
            limits.fallback_to_control_ip,
        );
        if ip != announced_ip {
            tracing::warn!(
                reply = %line.trim_end(),
                using = %ip,
                "backend announced 0.0.0.0 in its PASV reply; using the control connection's address instead (the backend should set its passive address, e.g. vsftpd's pasv_address)"
            );
        }
        SocketAddr::from((ip, port))
    };
    tracing::debug!(command, reply = %line.trim_end(), backend_data_addr = %data_addr, "backend passive reply");

    match tokio::time::timeout(limits.connect_timeout, connect_from(data_addr, local_ip)).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(err)) => Err(DataConnectError::ConnectFailed(
            anyhow::Error::new(err).context(format!(
                "failed to connect to backend data port {data_addr}"
            )),
        )),
        Err(_) => Err(DataConnectError::ConnectFailed(
            anyhow::Error::new(io::Error::new(
                io::ErrorKind::TimedOut,
                "connecting to the backend data port timed out",
            ))
            .context(format!(
                "failed to connect to backend data port {data_addr}"
            )),
        )),
    }
}

/// Relays bytes bidirectionally between the client's data connection and the backend's
/// data connection until either side closes. The data connection is treated as an opaque
/// byte stream; its contents are never interpreted as FTP protocol.
///
/// `idle_timeout` bounds inactivity, not total transfer time, so a slow-but-active upload (e.g.
/// over a mobile network) is never cut off, but a connection that goes completely silent is
/// detected and cleaned up rather than held open forever. While the client is still uploading,
/// the backend has nothing to send, so its silence alone does not count: the backend-to-client
/// direction starts its idle timer only once the upload direction has finished. Writes that stop
/// making progress are bounded by the same timeout.
pub async fn relay_bidirectional(
    client_data: &mut TcpStream,
    backend_data: &mut BackendStream,
    idle_timeout: Duration,
) -> Result<(u64, u64), RelayError> {
    let (mut client_read, mut client_write) = client_data.split();
    // A TLS stream can't be `split()` by reference like a TcpStream; `tokio::io::split` works
    // for both variants of `BackendStream`.
    let (mut backend_read, mut backend_write) = tokio::io::split(backend_data);
    let (upload_done, upload_finished) = tokio::sync::oneshot::channel::<()>();

    let upload = async {
        let total = copy_with_idle_timeout(
            &mut client_read,
            &mut backend_write,
            idle_timeout,
            Side::Client,
            Side::Backend,
            std::future::ready(()),
        )
        .await?;
        // The receiver is gone if the other direction already reached EOF; nothing to arm then.
        let _ = upload_done.send(());
        Ok(total)
    };
    let download = copy_with_idle_timeout(
        &mut backend_read,
        &mut client_write,
        idle_timeout,
        Side::Backend,
        Side::Client,
        // An upload that fails drops the sender, but `try_join!` cancels this direction then.
        async {
            let _ = upload_finished.await;
        },
    );

    tokio::try_join!(upload, download)
}

/// Which end of a relayed data transfer an error came from. A vehicle driving out of coverage
/// (`Client`) is routine for this gateway's clients; the same error from the `Backend` is ours to
/// look into -- hence the distinction in the logs and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Backend,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Backend => "backend",
        }
    }
}

/// A failed data relay: the underlying I/O error and the end it came from (reading from or
/// writing to that end failed, or that end went quiet past the idle timeout).
#[derive(Debug)]
pub struct RelayError {
    pub side: Side,
    pub source: io::Error,
}

impl RelayError {
    pub fn new(side: Side, source: io::Error) -> Self {
        Self { side, source }
    }

    pub fn kind(&self) -> io::ErrorKind {
        self.source.kind()
    }
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(f)
    }
}

impl std::error::Error for RelayError {}

/// Size of the buffer used to shuttle bytes between the client and backend data connections.
/// Larger than a typical default (8 KiB) to cut the number of read/write syscalls per MB
/// transferred during bulk uploads, this gateway's core workload.
const RELAY_BUFFER_BYTES: usize = 65536;

/// Copies from `reader` to `writer` until EOF, shutting down `writer` when the source is
/// exhausted (preserving TCP half-close: the other direction of the pair keeps running
/// independently). Returns a `TimedOut` error if, once `arm_read_timeout` has resolved, no byte
/// is read within `idle_timeout`, or if writing (or shutting down) makes no progress for that
/// long.
///
/// Errors are attributed to `reader_side` when reading (or going quiet) failed and to
/// `writer_side` when writing or shutting down failed or stalled.
///
/// A TLS peer that drops the TCP connection without `close_notify` surfaces as `UnexpectedEof`
/// on read; that is treated as a plain end-of-stream rather than a failure. Both directions of
/// this relay are guarded by the application-level reply on the control connection, not by TLS
/// truncation detection, so this loses nothing -- and many FTP servers close that way.
///
/// The idle timer is a single `Sleep` that gets reset rather than a fresh
/// `tokio::time::timeout` per call: re-wrapping every read and write would register and cancel a
/// new timer-wheel entry for every `RELAY_BUFFER_BYTES` chunk moved, for the whole duration of
/// every transfer -- the hottest loop in the gateway.
async fn copy_with_idle_timeout<R, W, A>(
    reader: &mut R,
    writer: &mut W,
    idle_timeout: Duration,
    reader_side: Side,
    writer_side: Side,
    arm_read_timeout: A,
) -> Result<u64, RelayError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    A: Future<Output = ()>,
{
    // On the heap: held inline, two of these would be part of every session task's future (and
    // large enough to overflow a thread's stack in unoptimized builds).
    let mut buf = vec![0u8; RELAY_BUFFER_BYTES];
    let mut total = 0u64;
    let mut read_timeout_armed = false;
    let sleep = tokio::time::sleep(idle_timeout);
    tokio::pin!(sleep);
    tokio::pin!(arm_read_timeout);
    loop {
        tokio::select! {
            biased;

            read_result = reader.read(&mut buf) => {
                let read = match read_result {
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => 0,
                    Err(err) => return Err(RelayError::new(reader_side, err)),
                };
                if read == 0 {
                    sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    tokio::select! {
                        biased;
                        result = writer.shutdown() => {
                            result.map_err(|err| RelayError::new(writer_side, err))?;
                        }
                        _ = &mut sleep => return Err(idle_timed_out(writer_side)),
                    }
                    return Ok(total);
                }
                // Written piece by piece so that the timeout measures lack of progress, not how
                // long a whole chunk takes on a slow link.
                let mut pending = &buf[..read];
                while !pending.is_empty() {
                    sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    tokio::select! {
                        biased;
                        result = writer.write(pending) => {
                            let written = result.map_err(|err| RelayError::new(writer_side, err))?;
                            if written == 0 {
                                return Err(RelayError::new(
                                    writer_side,
                                    io::ErrorKind::WriteZero.into(),
                                ));
                            }
                            pending = &pending[written..];
                        }
                        _ = &mut sleep => return Err(idle_timed_out(writer_side)),
                    }
                }
                total += read as u64;
                sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }

            _ = &mut arm_read_timeout, if !read_timeout_armed => {
                read_timeout_armed = true;
                sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
            }

            _ = &mut sleep, if read_timeout_armed => {
                return Err(idle_timed_out(reader_side));
            }
        }
    }
}

fn idle_timed_out(side: Side) -> RelayError {
    RelayError::new(
        side,
        io::Error::new(io::ErrorKind::TimedOut, "data connection idle timeout"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use crate::protocol::reply::{epsv_reply, pasv_reply};

    #[tokio::test]
    async fn opens_data_connection_via_backend_pasv() {
        let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = data_listener.accept().await.unwrap();
        });

        let control_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_addr = control_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = control_listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line, "PASV\r\n");
            let reply = pasv_reply(Ipv4Addr::LOCALHOST, data_port);
            stream.write_all(reply.as_bytes()).await.unwrap();
        });

        let control_stream = TcpStream::connect(control_addr).await.unwrap();
        let mut backend_control = BufReader::new(BackendStream::Plain(control_stream));

        let data_stream = open_backend_data_connection(&mut backend_control, None, limits())
            .await
            .unwrap();
        assert_eq!(data_stream.peer_addr().unwrap().port(), data_port);
    }

    /// A backend whose PASV reply points at a data listener; returns the control address and the
    /// data listener's address of that backend.
    async fn spawn_pasv_backend() -> (std::net::SocketAddr, TcpListener) {
        let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        let control_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let control_addr = control_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = control_listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let reply = pasv_reply(Ipv4Addr::LOCALHOST, data_port);
            stream.write_all(reply.as_bytes()).await.unwrap();
            // Keep the control connection open until the test is done with it.
            let _ = stream.read_line(&mut line).await;
        });
        (control_addr, data_listener)
    }

    #[tokio::test]
    async fn data_connection_is_made_from_the_given_local_ip() {
        let (control_addr, data_listener) = spawn_pasv_backend().await;
        let control = TcpStream::connect(control_addr).await.unwrap();
        let mut backend_control = BufReader::new(BackendStream::Plain(control));

        let data =
            open_backend_data_connection(&mut backend_control, Some(Ipv4Addr::LOCALHOST), limits())
                .await
                .unwrap();
        let (_accepted, peer) = data_listener.accept().await.unwrap();
        assert_eq!(peer.ip(), std::net::IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(data.local_addr().unwrap().ip(), peer.ip());
    }

    #[tokio::test]
    async fn data_connection_fails_when_the_local_ip_is_not_this_hosts() {
        let (control_addr, _data_listener) = spawn_pasv_backend().await;
        let control = TcpStream::connect(control_addr).await.unwrap();
        let mut backend_control = BufReader::new(BackendStream::Plain(control));

        // TEST-NET-3 (RFC 5737): never assigned to a real interface.
        let result = open_backend_data_connection(
            &mut backend_control,
            Some(Ipv4Addr::new(203, 0, 113, 9)),
            limits(),
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn an_unspecified_announced_address_is_replaced_by_the_control_address() {
        let control = Some(IpAddr::from([10, 0, 0, 5]));
        let unspecified = Ipv4Addr::UNSPECIFIED;
        assert_eq!(
            data_ip(unspecified, control, true),
            Ipv4Addr::new(10, 0, 0, 5)
        );
        // Switched off, or an address the backend really announced: taken literally.
        assert_eq!(data_ip(unspecified, control, false), unspecified);
        let announced = Ipv4Addr::new(192, 0, 2, 7);
        assert_eq!(data_ip(announced, control, true), announced);
        // No usable IPv4 control address to fall back to.
        assert_eq!(data_ip(unspecified, None, true), unspecified);
        assert_eq!(
            data_ip(
                unspecified,
                Some(IpAddr::from([0u16, 0, 0, 0, 0, 0, 0, 1])),
                true
            ),
            unspecified
        );
    }

    fn limits() -> DataConnectLimits {
        DataConnectLimits {
            reply_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(5),
            max_line_bytes: 4096,
            fallback_to_control_ip: true,
            passive_mode: BackendPassiveMode::Pasv,
        }
    }

    /// A control connection to a backend whose behavior is `script`, which gets the backend's
    /// side of the connection after it has received the `PASV` command.
    async fn control_with_backend<F, Fut>(script: F) -> BufReader<BackendStream>
    where
        F: FnOnce(BufReader<TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        control_expecting("PASV", script).await
    }

    /// Like `control_with_backend`, for a backend that is first sent `first_command`.
    async fn control_expecting<F, Fut>(
        first_command: &'static str,
        script: F,
    ) -> BufReader<BackendStream>
    where
        F: FnOnce(BufReader<TcpStream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("{first_command}\r\n"));
            script(stream).await;
        });
        let control = TcpStream::connect(addr).await.unwrap();
        BufReader::new(BackendStream::Plain(control))
    }

    fn epsv_limits() -> DataConnectLimits {
        DataConnectLimits {
            passive_mode: BackendPassiveMode::Epsv,
            ..limits()
        }
    }

    #[tokio::test]
    async fn epsv_connects_to_the_control_address_at_the_announced_port() {
        let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = data_listener.accept().await.unwrap();
        });
        let mut control = control_expecting("EPSV", move |mut stream| async move {
            stream
                .write_all(epsv_reply(data_port).as_bytes())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await;
        let data = open_backend_data_connection(&mut control, None, epsv_limits())
            .await
            .unwrap();
        assert_eq!(data.peer_addr().unwrap().port(), data_port);
    }

    #[tokio::test]
    async fn a_backend_rejecting_epsv_is_asked_for_pasv_on_the_same_connection() {
        let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = data_listener.accept().await.unwrap();
        });
        let mut control = control_expecting("EPSV", move |mut stream| async move {
            stream
                .write_all(b"502 Command not implemented.\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line, "PASV\r\n");
            stream
                .write_all(pasv_reply(Ipv4Addr::LOCALHOST, data_port).as_bytes())
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await;
        let data = open_backend_data_connection(&mut control, None, epsv_limits())
            .await
            .unwrap();
        assert_eq!(data.peer_addr().unwrap().port(), data_port);
    }

    #[tokio::test]
    async fn an_epsv_failure_that_is_not_a_rejection_does_not_fall_back() {
        let mut control = control_expecting("EPSV", |mut stream| async move {
            stream
                .write_all(b"425 Can't open data connection\r\n")
                .await
                .unwrap();
            // Anything further from the gateway would be a protocol slip; it must not ask again.
            let mut line = String::new();
            let n =
                tokio::time::timeout(Duration::from_millis(300), stream.read_line(&mut line)).await;
            assert!(n.is_err() || line.is_empty(), "unexpected command {line:?}");
        })
        .await;
        let result = open_backend_data_connection(&mut control, None, epsv_limits()).await;
        assert!(
            matches!(result, Err(DataConnectError::UnusableReply(_))),
            "{result:?}"
        );
    }

    fn is_control_error(result: &Result<TcpStream, DataConnectError>) -> bool {
        matches!(result, Err(DataConnectError::ControlConnection(_)))
    }

    #[tokio::test]
    async fn a_backend_that_never_answers_pasv_times_out_as_a_control_connection_failure() {
        let mut control = control_with_backend(|stream| async move {
            // Never replies; keep the connection open past the client's timeout.
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(stream);
        })
        .await;
        let started = std::time::Instant::now();
        let result = open_backend_data_connection(
            &mut control,
            None,
            DataConnectLimits {
                reply_timeout: Duration::from_millis(150),
                ..limits()
            },
        )
        .await;
        assert!(is_control_error(&result), "{result:?}");
        // Reported as a timeout, so the caller can count it as one.
        let io_kind = result
            .as_ref()
            .err()
            .and_then(|e| e.io_error())
            .map(|e| e.kind());
        assert_eq!(io_kind, Some(io::ErrorKind::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn an_overlong_pasv_reply_is_a_control_connection_failure() {
        let mut control = control_with_backend(|mut stream| async move {
            // No newline, well past the limit.
            let _ = stream.write_all(&[b'x'; 5000]).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        })
        .await;
        let result = open_backend_data_connection(
            &mut control,
            None,
            DataConnectLimits {
                max_line_bytes: 64,
                ..limits()
            },
        )
        .await;
        assert!(is_control_error(&result), "{result:?}");
    }

    #[tokio::test]
    async fn the_backend_closing_the_control_connection_is_a_control_connection_failure() {
        let mut control = control_with_backend(|stream| async move { drop(stream) }).await;
        let result = open_backend_data_connection(&mut control, None, limits()).await;
        assert!(is_control_error(&result), "{result:?}");
    }

    #[tokio::test]
    async fn a_complete_but_unusable_reply_leaves_the_control_connection_in_step() {
        let mut control = control_with_backend(|mut stream| async move {
            stream
                .write_all(b"425 Can't open data connection\r\n")
                .await
                .unwrap();
            stream.write_all(b"200 next reply\r\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await;
        let result = open_backend_data_connection(&mut control, None, limits()).await;
        assert!(
            matches!(result, Err(DataConnectError::UnusableReply(_))),
            "{result:?}"
        );

        // The 425 was consumed whole, so the next line read is the *next* reply.
        let mut next = String::new();
        control.read_line(&mut next).await.unwrap();
        assert_eq!(next, "200 next reply\r\n");
    }

    #[tokio::test]
    async fn failing_to_connect_to_the_announced_data_port_is_only_a_data_connection_failure() {
        // A port that nothing listens on.
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        let mut control = control_with_backend(move |mut stream| async move {
            let reply = pasv_reply(Ipv4Addr::LOCALHOST, closed_port);
            stream.write_all(reply.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        })
        .await;
        let result = open_backend_data_connection(&mut control, None, limits()).await;
        assert!(
            matches!(result, Err(DataConnectError::ConnectFailed(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn connecting_to_an_unresponsive_data_port_is_bounded_by_the_connect_timeout() {
        // TEST-NET-1 (RFC 5737) is not routed: the connect either hangs until the timeout or
        // fails at once, depending on the network; either way it must end quickly.
        let mut control = control_with_backend(|mut stream| async move {
            let reply = pasv_reply(Ipv4Addr::new(192, 0, 2, 1), 40000);
            stream.write_all(reply.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        })
        .await;
        let started = std::time::Instant::now();
        let result = open_backend_data_connection(
            &mut control,
            None,
            DataConnectLimits {
                connect_timeout: Duration::from_millis(200),
                ..limits()
            },
        )
        .await;
        assert!(
            matches!(result, Err(DataConnectError::ConnectFailed(_))),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn relay_moves_bytes_both_directions() {
        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let accept_client = tokio::spawn(async move { client_listener.accept().await.unwrap().0 });
        let mut client_side_b = TcpStream::connect(client_addr).await.unwrap();
        let mut client_data = accept_client.await.unwrap();

        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let accept_backend =
            tokio::spawn(async move { backend_listener.accept().await.unwrap().0 });
        let mut backend_side_b = TcpStream::connect(backend_addr).await.unwrap();
        let mut backend_data = BackendStream::Plain(accept_backend.await.unwrap());

        let relay_task = tokio::spawn(async move {
            relay_bidirectional(&mut client_data, &mut backend_data, Duration::from_secs(5)).await
        });

        // `client_side_b` plays the role of the real FTP client sending a file.
        client_side_b.write_all(b"hello from client").await.unwrap();
        client_side_b.shutdown().await.unwrap();

        // `backend_side_b` plays the role of the backend receiving the file and replying.
        let mut received = Vec::new();
        backend_side_b.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"hello from client");

        backend_side_b.write_all(b"ack from backend").await.unwrap();
        backend_side_b.shutdown().await.unwrap();

        let mut received_back = Vec::new();
        client_side_b.read_to_end(&mut received_back).await.unwrap();
        assert_eq!(received_back, b"ack from backend");

        relay_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn relay_times_out_when_both_sides_go_silent() {
        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let accept_client = tokio::spawn(async move { client_listener.accept().await.unwrap().0 });
        let _client_side_b = TcpStream::connect(client_addr).await.unwrap();
        let mut client_data = accept_client.await.unwrap();

        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let accept_backend =
            tokio::spawn(async move { backend_listener.accept().await.unwrap().0 });
        let _backend_side_b = TcpStream::connect(backend_addr).await.unwrap();
        let mut backend_data = BackendStream::Plain(accept_backend.await.unwrap());

        // Neither side ever sends anything or closes; the relay must time out rather than
        // hang forever.
        let err = relay_bidirectional(
            &mut client_data,
            &mut backend_data,
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        // Mid-upload, it is the client that is expected to be sending.
        assert_eq!(err.side, Side::Client);
    }

    /// An upload only moves bytes one way: the backend stays silent on the data connection the
    /// whole time, which must not count as idleness while the client is still sending.
    #[tokio::test]
    async fn a_slow_upload_longer_than_the_idle_timeout_is_not_cut_off() {
        let (mut client_data, mut client_side_b) = tcp_pair().await;
        let (backend_stream, mut backend_side_b) = tcp_pair().await;
        let mut backend_data = BackendStream::Plain(backend_stream);

        let relay_task = tokio::spawn(async move {
            relay_bidirectional(
                &mut client_data,
                &mut backend_data,
                Duration::from_millis(300),
            )
            .await
        });
        let backend_task = tokio::spawn(async move {
            let mut received = Vec::new();
            backend_side_b.read_to_end(&mut received).await.unwrap();
            received.len()
        });

        // 20 chunks, 50ms apart: about 1s in total, never quiet for anywhere near 300ms. Write
        // errors are ignored so that a failure is reported by the relay's own result below.
        for _ in 0..20 {
            let _ = client_side_b.write_all(b"x").await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = client_side_b.shutdown().await;

        let (uploaded, _) = relay_task.await.unwrap().expect("upload was cut off");
        assert_eq!(uploaded, 20);
        assert_eq!(backend_task.await.unwrap(), 20);
    }

    #[tokio::test]
    async fn a_backend_that_stops_receiving_is_blamed_on_the_backend() {
        let (mut client_data, mut client_side_b) = tcp_pair().await;
        let (backend_stream, _backend_side_b) = tcp_pair().await;
        let mut backend_data = BackendStream::Plain(backend_stream);

        // Far more than the socket buffers can absorb, so the relay's write stalls.
        let sender = tokio::spawn(async move {
            let chunk = vec![0u8; RELAY_BUFFER_BYTES];
            while client_side_b.write_all(&chunk).await.is_ok() {}
        });

        let err = tokio::time::timeout(
            Duration::from_secs(30),
            relay_bidirectional(
                &mut client_data,
                &mut backend_data,
                Duration::from_millis(300),
            ),
        )
        .await
        .expect("a stalled write was never detected")
        .unwrap_err();
        assert_eq!(err.side, Side::Backend);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        sender.abort();
    }

    #[tokio::test]
    async fn a_backend_that_never_closes_after_the_upload_is_blamed_on_the_backend() {
        let (mut client_data, mut client_side_b) = tcp_pair().await;
        let (backend_stream, _backend_side_b) = tcp_pair().await;
        let mut backend_data = BackendStream::Plain(backend_stream);

        client_side_b.write_all(b"whole file").await.unwrap();
        client_side_b.shutdown().await.unwrap();

        let err = relay_bidirectional(
            &mut client_data,
            &mut backend_data,
            Duration::from_millis(300),
        )
        .await
        .unwrap_err();
        assert_eq!(err.side, Side::Backend);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// Both ends connected, the client then dropping the data connection abruptly (RST) mid-way.
    async fn relay_with_client_reset_after(payload: &[u8]) -> RelayError {
        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let accept_client = tokio::spawn(async move { client_listener.accept().await.unwrap().0 });
        let mut client_side_b = TcpStream::connect(client_addr).await.unwrap();
        let mut client_data = accept_client.await.unwrap();

        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let accept_backend =
            tokio::spawn(async move { backend_listener.accept().await.unwrap().0 });
        let _backend_side_b = TcpStream::connect(backend_addr).await.unwrap();
        let mut backend_data = BackendStream::Plain(accept_backend.await.unwrap());

        client_side_b.write_all(payload).await.unwrap();
        // A zero linger makes the drop send RST. The deprecation is about blocking on drop for a
        // nonzero linger, which does not apply here.
        #[allow(deprecated)]
        client_side_b.set_linger(Some(Duration::ZERO)).unwrap();
        drop(client_side_b);

        relay_bidirectional(&mut client_data, &mut backend_data, Duration::from_secs(5))
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn a_client_that_resets_the_data_connection_is_blamed_on_the_client() {
        let err = relay_with_client_reset_after(b"partial").await;
        assert_eq!(err.side, Side::Client);
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    }

    #[tokio::test]
    async fn going_quiet_is_blamed_on_the_end_being_read() {
        let (mut quiet, _quiet_peer) = tcp_pair().await;
        let (mut sink, _sink_peer) = tcp_pair().await;
        let (mut quiet_read, _) = quiet.split();
        let (_, mut sink_write) = sink.split();
        let err = copy_with_idle_timeout(
            &mut quiet_read,
            &mut sink_write,
            Duration::from_millis(50),
            Side::Backend,
            Side::Client,
            std::future::ready(()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.side, Side::Backend);
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    async fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let connected = TcpStream::connect(addr).await.unwrap();
        (accept.await.unwrap(), connected)
    }
}
