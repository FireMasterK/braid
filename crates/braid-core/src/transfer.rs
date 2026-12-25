//! Payload transfers, the out-of-band byte channel used by file shares.
//!
//! A packet announces `payloadSize` and `payloadTransferInfo: {"port": N}`.
//! The *sender* of the packet is the side that listens; the *receiver* connects
//! to that port and reads exactly `payloadSize` bytes.
//!
//! The payload connection is encrypted with the same certificate as the main
//! channel, but its roles are the mirror image: the sender (which listens)
//! accepts as the TLS **server** and the receiver (which connects) is the TLS
//! **client**: a device that opens a TCP connection is the TLS client for that
//! connection.
//!
//! Ports come from 1739-1764, with 1739 being the historical fallback when a
//! peer announces no port at all.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use aws_lc_rs::digest::{Context as DigestContext, SHA256};
use braid_proto::Packet;
use crossfire::{MAsyncTx, mpsc};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::plugin::PluginContext;
use crate::transport::TlsStream;
use crate::trust::Certificate;

/// The first payload port.
pub const PAYLOAD_PORT_START: u16 = 1739;
/// The last payload port.
pub const PAYLOAD_PORT_END: u16 = 1764;
/// The port older peers assume when `payloadTransferInfo` is absent.
pub const FALLBACK_PAYLOAD_PORT: u16 = 1739;
/// Refuse payloads larger than this, to bound disk and memory use.
pub const MAX_PAYLOAD_SIZE: u64 = 8 * 1024 * 1024 * 1024;
/// Chunk size for copying payload bytes.
const CHUNK: usize = 64 * 1024;
/// How long to wait for bytes past the announced size before closing.
///
/// A peer that announced the right size closes immediately, so this only costs
/// time on the rare transfer where the announcement was short.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Where a transfer reports the bytes it has moved so far.
///
/// The channel is unbounded so a slow consumer can never stall a transfer; the
/// daemon drops progress when nothing is listening.
pub type ProgressSink = Option<MAsyncTx<mpsc::List<u64>>>;

/// Report cumulative progress, ignoring the case where nobody is listening.
fn report(sink: &ProgressSink, bytes: u64) {
    if let Some(sink) = sink {
        // The queue is unbounded, so this only fails once the receiver is gone.
        let _ = sink.try_send(bytes);
    }
}

/// What a completed transfer moved, and what it hashed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferStats {
    /// Number of bytes copied.
    pub bytes: u64,
    /// Lowercase hex SHA-256 of exactly the bytes copied.
    pub sha256: String,
}

/// A listening payload socket, one per outgoing transfer.
#[derive(Debug)]
pub struct PayloadServer {
    listener: TcpListener,
    port: u16,
    certificate: Arc<Certificate>,
}

impl PayloadServer {
    /// Bind the first free port in the protocol's range.
    ///
    /// `certificate` is this device's TLS identity: the peer that fetches the
    /// payload completes a TLS handshake with us as the server, so it has to
    /// be the same certificate the peer paired with.
    pub async fn bind(certificate: Arc<Certificate>) -> Result<Self> {
        let mut last_error = None;
        for port in PAYLOAD_PORT_START..=PAYLOAD_PORT_END {
            match TcpListener::bind(("0.0.0.0", port)).await {
                Ok(listener) => {
                    let port = listener.local_addr()?.port();
                    return Ok(Self { listener, port, certificate });
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("no payload port was available"))
            .context("binding a payload transfer port"))
    }

    /// The port a peer should connect to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Serve one connection, copying `size` bytes out of `reader`.
    ///
    /// The listener is consumed: after this returns, the port is free again.
    /// `progress` receives the cumulative byte count as the copy runs.
    ///
    /// A zero-byte payload still waits for the peer to connect but does not
    /// insist on a TLS handshake: a peer creates the destination file for an
    /// empty share and then hangs up without one.
    pub async fn send_reader<R>(
        self,
        mut reader: R,
        size: u64,
        timeout: Duration,
        progress: ProgressSink,
    ) -> Result<TransferStats>
    where
        R: AsyncRead + Unpin,
    {
        if size > MAX_PAYLOAD_SIZE {
            bail!("payload of {size} bytes exceeds the {MAX_PAYLOAD_SIZE} byte limit");
        }

        let accept = async {
            let (stream, address) = self.listener.accept().await?;
            tracing::debug!(%address, port = self.port, size, "payload peer connected");
            Ok::<TcpStream, std::io::Error>(stream)
        };
        let stream = tokio::time::timeout(timeout, accept)
            .await
            .context("timed out waiting for the payload receiver")?
            .context("accepting the payload connection")?;
        stream.set_nodelay(true).ok();

        // The receiver dials this port and then acts as the TLS client, so we
        // answer as the TLS server with the certificate it paired with.
        let Some(mut stream) = self.handshake(stream, size, timeout).await? else {
            return Ok(TransferStats { bytes: 0, sha256: sha256_bytes(&[]) });
        };

        let copy = async {
            let mut hasher = DigestContext::new(&SHA256);
            let mut buffer = vec![0u8; CHUNK];
            let mut remaining = size;
            while remaining > 0 {
                let want = remaining.min(CHUNK as u64) as usize;
                let read = reader.read(&mut buffer[..want]).await?;
                if read == 0 {
                    bail!("the payload source ended {remaining} bytes early");
                }
                hasher.update(&buffer[..read]);
                stream.write_all(&buffer[..read]).await?;
                remaining -= read as u64;
                report(&progress, size - remaining);
            }
            stream.flush().await?;
            stream.shutdown().await.ok();
            Ok::<TransferStats, anyhow::Error>(TransferStats {
                bytes: size,
                sha256: hex::encode(hasher.finish()),
            })
        };

        tokio::time::timeout(timeout, copy).await.context("timed out sending the payload")?
    }

    /// Serve one connection, sending a file.
    pub async fn send_file(
        self,
        path: PathBuf,
        timeout: Duration,
        progress: ProgressSink,
    ) -> Result<TransferStats> {
        let file = tokio::fs::File::open(&path)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        let size = file.metadata().await?.len();
        self.send_reader(file, size, timeout, progress).await
    }

    /// Serve one connection, sending an in-memory buffer.
    pub async fn send_bytes(
        self,
        bytes: Vec<u8>,
        timeout: Duration,
        progress: ProgressSink,
    ) -> Result<TransferStats> {
        let size = bytes.len() as u64;
        self.send_reader(std::io::Cursor::new(bytes), size, timeout, progress).await
    }

    /// Complete the payload TLS handshake, tolerating a peer that hangs up
    /// instead of handshaking when there is nothing to read.
    ///
    /// A peer creates the destination file for an empty share and then closes
    /// the payload connection without a TLS handshake. No bytes are at stake,
    /// so that is a completed transfer rather than a failure.
    async fn handshake(
        &self,
        stream: TcpStream,
        size: u64,
        timeout: Duration,
    ) -> Result<Option<TlsStream>> {
        match accept_payload(stream, &self.certificate, timeout).await {
            Ok(stream) => Ok(Some(stream)),
            Err(error) if size == 0 => {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    "an empty payload peer closed without a handshake"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

/// Where a peer's payload socket is, and how to authenticate to it.
///
/// The announcement carries the port; the peer comes from the main channel.
/// `certificate` is this device's identity for the payload TLS handshake, which
/// the sender answers as the server.
#[derive(Debug, Clone, Copy)]
pub struct PayloadRequest<'a> {
    /// The peer's address.
    pub peer: SocketAddr,
    /// The announced payload port.
    pub port: u16,
    /// This device's certificate for the payload handshake.
    pub certificate: &'a Certificate,
    /// The announced payload size in bytes, or `None` when the peer announced
    /// none (or a negative one, which means "read until the stream closes").
    pub size: Option<u64>,
    /// How long the connection and copy may take.
    pub timeout: Duration,
}

/// Connect to a sender's payload socket and copy its bytes into a temporary
/// file beside `destination`, renaming it into place only once the transfer is
/// complete and, when given, the hash matches.
///
/// An unknown size is read until the sender closes the connection, capped by
/// [`MAX_PAYLOAD_SIZE`].
pub async fn receive_file(
    request: PayloadRequest<'_>,
    destination: &Path,
    expected_sha256: Option<&str>,
    progress: ProgressSink,
) -> Result<TransferStats> {
    let PayloadRequest { peer, port, certificate, size, timeout } = request;
    let announced = size;
    let limit = size.unwrap_or(MAX_PAYLOAD_SIZE);
    if limit > MAX_PAYLOAD_SIZE {
        bail!("payload of {limit} bytes exceeds the {MAX_PAYLOAD_SIZE} byte limit");
    }

    let stream = connect(peer, port, certificate, timeout).await?;
    let temporary = temporary_path(destination);

    let copy = async {
        let mut stream = stream;
        let mut file = tokio::fs::File::create(&temporary)
            .await
            .with_context(|| format!("creating {}", temporary.display()))?;
        let mut hasher = DigestContext::new(&SHA256);
        let mut buffer = vec![0u8; CHUNK];
        let mut remaining = limit;
        let mut copied = 0u64;
        while remaining > 0 {
            let want = remaining.min(CHUNK as u64) as usize;
            let read = stream.read(&mut buffer[..want]).await?;
            if read == 0 {
                // An announced size is a contract; without one, EOF is the end.
                if announced.is_some() {
                    bail!("the payload ended {remaining} bytes early");
                }
                break;
            }
            hasher.update(&buffer[..read]);
            file.write_all(&buffer[..read]).await?;
            remaining -= read as u64;
            copied += read as u64;
            report(&progress, copied);
        }

        // Some peers under-report a file's size. Once the announced bytes have
        // arrived, give the sender a moment to prove it has more to say instead
        // of truncating the file and then failing the hash check.
        if announced.is_some() {
            loop {
                match tokio::time::timeout(DRAIN_GRACE, stream.read(&mut buffer)).await {
                    Ok(Ok(0)) => break,
                    Ok(Ok(read)) => {
                        if copied + read as u64 > MAX_PAYLOAD_SIZE {
                            bail!("payload exceeds the {MAX_PAYLOAD_SIZE} byte limit");
                        }
                        hasher.update(&buffer[..read]);
                        file.write_all(&buffer[..read]).await?;
                        copied += read as u64;
                        report(&progress, copied);
                    }
                    Ok(Err(error)) => return Err(error.into()),
                    // Nothing more arrived: the announcement was accurate.
                    Err(_) => break,
                }
            }
        }

        file.flush().await?;
        Ok::<(u64, String), anyhow::Error>((copied, hex::encode(hasher.finish())))
    };

    let (bytes, sha256) = match tokio::time::timeout(timeout, copy).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => {
            tokio::fs::remove_file(&temporary).await.ok();
            return Err(error);
        }
        Err(_) => {
            tokio::fs::remove_file(&temporary).await.ok();
            bail!("timed out receiving the payload");
        }
    };

    if let Some(expected) = expected_sha256 {
        let expected = expected.trim().to_ascii_lowercase();
        // Not every peer puts a SHA-256 here: notification icons use the same
        // member for an MD5 cache name, and share plugins in the wild send
        // nothing. Only verify a digest this receiver can actually compute.
        if is_sha256(&expected) && expected != sha256 {
            tokio::fs::remove_file(&temporary).await.ok();
            bail!("payload hash mismatch: expected {expected}, got {sha256}");
        }
    }

    tokio::fs::rename(&temporary, destination)
        .await
        .with_context(|| format!("moving the payload into {}", destination.display()))?;

    Ok(TransferStats { bytes, sha256 })
}

/// Announce `path` on `packet`, serve one payload connection from it, and send
/// the packet.
///
/// The caller owns the body: this only adds `payloadSize` and
/// `payloadTransferInfo` once a port is bound. The returned task resolves when
/// the peer has finished fetching the bytes, so a caller can keep a temporary
/// source alive until then or report the transfer's outcome.
pub async fn offer_file(
    ctx: &PluginContext,
    mut packet: Packet,
    path: PathBuf,
    timeout: Duration,
    progress: ProgressSink,
) -> Result<JoinHandle<Result<TransferStats>>> {
    let metadata =
        tokio::fs::metadata(&path).await.with_context(|| format!("reading {}", path.display()))?;
    if !metadata.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if metadata.len() > MAX_PAYLOAD_SIZE {
        bail!("{} is larger than the {MAX_PAYLOAD_SIZE} byte limit", path.display());
    }

    let certificate = ctx
        .services
        .certificate()
        .context("this device has no certificate for payload transfers")?;
    let server = PayloadServer::bind(certificate).await?;
    packet.set_payload(metadata.len(), server.port());

    let transfer = tokio::spawn(async move { server.send_file(path, timeout, progress).await });
    if let Err(error) = ctx.send_packet(packet).await {
        transfer.abort();
        return Err(error);
    }
    Ok(transfer)
}

/// Fetch the payload a peer announced and write it to `destination`.
///
/// The packet must carry a payload size or transfer info; a peer that announced
/// neither has nothing to fetch. `expected_sha256` is checked when it is a
/// digest this receiver can compute.
pub async fn accept_file(
    ctx: &PluginContext,
    packet: &Packet,
    destination: PathBuf,
    expected_sha256: Option<String>,
    timeout: Duration,
    progress: ProgressSink,
) -> Result<TransferStats> {
    let size = packet.payload_size();
    if size.is_none() && packet.payload_transfer_info().is_none() {
        bail!("the payload announced no size or transfer info");
    }
    let port = packet.payload_port().unwrap_or(FALLBACK_PAYLOAD_PORT);
    let address = ctx.peer_address().await?;
    let certificate = ctx
        .services
        .certificate()
        .context("this device has no certificate for payload transfers")?;

    receive_file(
        PayloadRequest { peer: address, port, certificate: certificate.as_ref(), size, timeout },
        &destination,
        expected_sha256.as_deref(),
        progress,
    )
    .await
}

/// Pick a path that does not collide with an existing file.
pub fn unique_path(directory: &Path, filename: &str) -> PathBuf {
    let candidate = directory.join(filename);
    if !candidate.exists() {
        return candidate;
    }

    let (stem, extension) = match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (filename, None),
    };
    for index in 1..10_000 {
        let name = match extension {
            Some(extension) => format!("{stem} ({index}).{extension}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = directory.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    directory.join(format!("{stem}-{}", std::process::id()))
}

/// Connect to a sender's payload socket and return the bytes in memory.
pub async fn receive_bytes(request: PayloadRequest<'_>) -> Result<Vec<u8>> {
    let PayloadRequest { peer, port, certificate, size, timeout } = request;
    let announced = size;
    let limit = size.unwrap_or(MAX_PAYLOAD_SIZE);
    if limit > MAX_PAYLOAD_SIZE {
        bail!("payload of {limit} bytes exceeds the {MAX_PAYLOAD_SIZE} byte limit");
    }
    let mut stream = connect(peer, port, certificate, timeout).await?;
    let mut bytes = Vec::with_capacity(limit.min(1024 * 1024) as usize);

    let read = async {
        let mut remaining = limit;
        let mut buffer = vec![0u8; CHUNK];
        while remaining > 0 {
            let want = remaining.min(CHUNK as u64) as usize;
            let read = stream.read(&mut buffer[..want]).await?;
            if read == 0 {
                if announced.is_some() {
                    bail!("the payload ended {remaining} bytes early");
                }
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
            remaining -= read as u64;
        }
        Ok::<(), anyhow::Error>(())
    };

    tokio::time::timeout(timeout, read).await.context("timed out receiving the payload")??;
    Ok(bytes)
}

/// Hash a file the way a `payloadHash` member expects.
pub async fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        tokio::fs::File::open(path).await.with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = DigestContext::new(&SHA256);
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let read = file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finish()))
}

/// Lowercase hex SHA-256 of an in-memory payload.
pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex::encode(aws_lc_rs::digest::digest(&SHA256, bytes).as_ref())
}

/// Connect to a peer's payload port and wrap the socket in TLS as the client.
///
/// A KDE Connect device is the TLS client when it opens an auxiliary
/// connection, so the side that announced the port answers as the server.
async fn connect(
    peer: SocketAddr,
    port: u16,
    certificate: &Certificate,
    timeout: Duration,
) -> Result<TlsStream> {
    let address = SocketAddr::new(peer.ip(), port);
    let stream = tokio::time::timeout(timeout, TcpStream::connect(address))
        .await
        .with_context(|| format!("timed out connecting to the payload port {address}"))?
        .with_context(|| format!("connecting to the payload port {address}"))?;
    stream.set_nodelay(true).ok();

    let connector = tokio_rustls::TlsConnector::from(certificate.client_config()?);
    // The certificate is self-signed and the peer's identity was pinned during
    // pairing, so the name here only has to satisfy rustls's API; trust comes
    // from the pairing, exactly as on the main channel.
    let server_name = rustls::pki_types::ServerName::try_from("braid")
        .expect("`braid` is a valid DNS name")
        .to_owned();

    let tls = tokio::time::timeout(timeout, connector.connect(server_name, stream))
        .await
        .with_context(|| format!("timed out during the payload TLS handshake with {address}"))?
        .with_context(|| format!("completing the payload TLS handshake with {address}"))?;
    Ok(TlsStream::Client(Box::new(tls)))
}

/// Answer a payload connection as the TLS server.
async fn accept_payload(
    stream: TcpStream,
    certificate: &Certificate,
    timeout: Duration,
) -> Result<TlsStream> {
    let acceptor = tokio_rustls::TlsAcceptor::from(certificate.server_config()?);
    let tls = tokio::time::timeout(timeout, acceptor.accept(stream))
        .await
        .context("timed out during the payload TLS handshake")?
        .context("completing the payload TLS handshake")?;
    Ok(TlsStream::Server(Box::new(tls)))
}

/// A sibling of `destination` that will not collide with an existing file.
fn temporary_path(destination: &Path) -> PathBuf {
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(".braid-part");
    destination.with_file_name(name)
}

/// Whether a `payloadHash` value is a SHA-256 digest, the only algorithm
/// [`receive_file`] can check.
fn is_sha256(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 0))
    }

    /// A device certificate, one per simulated peer.
    fn certificate(name: &str) -> Arc<Certificate> {
        Arc::new(Certificate::generate(name).expect("generating a test certificate"))
    }

    /// A request pointing at the local test listener.
    fn request<'a>(
        port: u16,
        certificate: &'a Certificate,
        size: u64,
        timeout: Duration,
    ) -> PayloadRequest<'a> {
        PayloadRequest { peer: peer(), port, certificate, size: Some(size), timeout }
    }

    /// A request for a payload whose size the peer did not announce.
    fn streaming_request<'a>(
        port: u16,
        certificate: &'a Certificate,
        timeout: Duration,
    ) -> PayloadRequest<'a> {
        PayloadRequest { peer: peer(), port, certificate, size: None, timeout }
    }

    #[tokio::test]
    async fn binds_inside_the_protocol_range() {
        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        assert!((PAYLOAD_PORT_START..=PAYLOAD_PORT_END).contains(&server.port()));
    }

    #[tokio::test]
    async fn round_trips_bytes_with_a_hash() {
        let payload = b"braid payload".to_vec();
        let expected = payload.clone();
        let expected_len = expected.len() as u64;
        let receiver = certificate("receiver");

        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(payload, Duration::from_secs(5), None).await.unwrap()
        });

        let received =
            receive_bytes(request(port, receiver.as_ref(), expected_len, Duration::from_secs(5)))
                .await
                .unwrap();

        let sender_stats = sender.await.unwrap();
        assert_eq!(received, expected);
        assert_eq!(sender_stats.bytes, expected_len);
        assert_eq!(sender_stats.sha256, sha256_hex(&expected));
    }

    #[tokio::test]
    async fn streams_a_file_to_a_destination() {
        let directory = tempdir();
        let source = directory.join("source.bin");
        let destination = directory.join("received.bin");
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&source, &bytes).await.unwrap();
        let receiver = certificate("receiver");

        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let source_clone = source.clone();
        let sender = tokio::spawn(async move {
            server.send_file(source_clone, Duration::from_secs(5), None).await.unwrap()
        });

        let stats = receive_file(
            request(port, receiver.as_ref(), bytes.len() as u64, Duration::from_secs(5)),
            &destination,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(stats.bytes, bytes.len() as u64);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), bytes);
        sender.await.unwrap();
        assert!(!temporary_path(&destination).exists());
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn rejects_a_hash_mismatch_and_leaves_no_file() {
        let directory = tempdir();
        let destination = directory.join("received.bin");
        let receiver = certificate("receiver");

        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(b"hello".to_vec(), Duration::from_secs(5), None).await
        });

        let result = receive_file(
            request(port, receiver.as_ref(), 5, Duration::from_secs(5)),
            &destination,
            Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            None,
        )
        .await;

        let error = result.unwrap_err().to_string();
        assert!(error.contains("hash mismatch"), "{error}");
        assert!(!destination.exists());
        assert!(!temporary_path(&destination).exists());
        sender.await.unwrap().ok();
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn ignores_a_payload_hash_it_cannot_check() {
        // Notification uploads put an MD5 in the same member; a file arriving
        // with one must not fail a comparison that cannot apply to it.
        let directory = tempdir();
        let destination = directory.join("received.bin");
        let receiver = certificate("receiver");

        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(b"hello".to_vec(), Duration::from_secs(5), None).await
        });

        let stats = receive_file(
            request(port, receiver.as_ref(), 5, Duration::from_secs(5)),
            &destination,
            Some("5d41402abc4b2a76b9719d911017c592"),
            None,
        )
        .await
        .unwrap();

        assert_eq!(stats.bytes, 5);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), b"hello");
        sender.await.unwrap().unwrap();
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn rejects_truncated_payloads() {
        let receiver = certificate("receiver");
        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(b"short".to_vec(), Duration::from_secs(5), None).await
        });

        let result =
            receive_bytes(request(port, receiver.as_ref(), 64, Duration::from_secs(5))).await;

        assert!(result.unwrap_err().to_string().contains("ended"));
        sender.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn streams_a_payload_with_an_unknown_size() {
        // A peer may omit `payloadSize` (or send a negative one); EOF then ends
        // the transfer. Some peers do this for share packets.
        let receiver = certificate("receiver");
        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let payload = b"unannounced payload".to_vec();
        let expected = payload.clone();
        let sender = tokio::spawn(async move {
            server.send_bytes(payload, Duration::from_secs(5), None).await.unwrap()
        });

        let received =
            receive_bytes(streaming_request(port, receiver.as_ref(), Duration::from_secs(5)))
                .await
                .unwrap();

        assert_eq!(received, expected);
        sender.await.unwrap();
    }

    #[tokio::test]
    async fn streams_a_file_with_an_unknown_size() {
        let directory = tempdir();
        let destination = directory.join("received.bin");
        let bytes: Vec<u8> = (0..70_000u32).map(|i| (i % 241) as u8).collect();
        let receiver = certificate("receiver");

        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let payload = bytes.clone();
        let sender = tokio::spawn(async move {
            server.send_bytes(payload, Duration::from_secs(5), None).await.unwrap()
        });

        let stats = receive_file(
            streaming_request(port, receiver.as_ref(), Duration::from_secs(5)),
            &destination,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(stats.bytes, bytes.len() as u64);
        assert_eq!(stats.sha256, sha256_hex(&bytes));
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), bytes);
        sender.await.unwrap();
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn keeps_bytes_past_an_under_reported_size() {
        // Some peers under-report a payload size; truncating at the announced
        // length would corrupt the file and then fail the hash check, so the
        // tail must be kept.
        let directory = tempdir();
        let destination = directory.join("received.bin");
        let receiver = certificate("receiver");

        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(b"0123456789".to_vec(), Duration::from_secs(5), None).await.unwrap()
        });

        let stats = receive_file(
            request(port, receiver.as_ref(), 4, Duration::from_secs(5)),
            &destination,
            None,
            None,
        )
        .await
        .unwrap();

        assert_eq!(stats.bytes, 10);
        assert_eq!(tokio::fs::read(&destination).await.unwrap(), b"0123456789");
        sender.await.unwrap();
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn refuses_oversized_announcements() {
        let receiver = certificate("receiver");
        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let result = server
            .send_reader(
                std::io::Cursor::new(Vec::new()),
                MAX_PAYLOAD_SIZE + 1,
                Duration::from_millis(10),
                None,
            )
            .await;
        assert!(result.unwrap_err().to_string().contains("exceeds"));

        let result = receive_bytes(request(
            1739,
            receiver.as_ref(),
            MAX_PAYLOAD_SIZE + 1,
            Duration::from_millis(10),
        ))
        .await;
        assert!(result.unwrap_err().to_string().contains("exceeds"));
    }

    #[tokio::test]
    async fn an_empty_payload_survives_a_peer_that_never_handshakes() {
        // A peer creates the file for an empty share and then drops the
        // payload socket without a TLS handshake. Nothing is at stake, so the
        // share must not be reported as a failure.
        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(Vec::new(), Duration::from_secs(5), None).await
        });

        // Connect and immediately hang up, exactly like the phone does.
        let peer = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        drop(peer);

        let stats = sender.await.unwrap().expect("an empty share must succeed");
        assert_eq!(stats.bytes, 0);
        assert_eq!(stats.sha256, sha256_hex(&[]));
    }

    #[tokio::test]
    async fn a_plaintext_fetcher_cannot_read_the_payload() {
        // KDE Connect serves payloads over TLS: a peer that speaks plain TCP
        // would otherwise store the TLS record stream as file contents.
        let server = PayloadServer::bind(certificate("sender")).await.unwrap();
        let port = server.port();
        let sender = tokio::spawn(async move {
            server.send_bytes(b"secret".to_vec(), Duration::from_secs(5), None).await
        });

        let mut plaintext = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        plaintext.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();

        let mut buffer = [0u8; 16];
        let read = tokio::time::timeout(Duration::from_secs(5), plaintext.read(&mut buffer)).await;
        let leaked = matches!(read, Ok(Ok(count)) if buffer[..count].starts_with(b"secret"));
        assert!(!leaked, "the payload was readable without a TLS handshake");

        drop(plaintext);
        sender.await.ok();
    }

    #[tokio::test]
    async fn a_plaintext_server_is_refused_by_the_fetcher() {
        // The mirror image: a peer that announces a payload but serves it in
        // the clear must not be accepted, or the download would hash a TLS
        // handshake instead of a file.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let receiver = certificate("receiver");

        let sender = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"not a tls record").await.ok();
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let result = receive_file(
            request(port, receiver.as_ref(), 14, Duration::from_secs(5)),
            &tempdir().join("received.bin"),
            None,
            None,
        )
        .await;

        assert!(result.is_err(), "a plaintext payload server was accepted");
        sender.await.ok();
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes).as_ref())
    }

    fn tempdir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "braid-transfer-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}
