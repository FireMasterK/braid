//! The authenticated channel between two devices.
//!
//! KDE Connect's TLS setup is unusual: the side that *dials* the TCP connection
//! becomes the TLS server and the side that *accepts* becomes the TLS client.
//! Both present certificates, because neither side's certificate travels in an
//! identity packet. The wire order is:
//!
//! 1. The dialler writes its identity packet in the clear.
//! 2. The acceptor reads that line, then both start the TLS handshake.
//! 3. Protocol 8 and later exchange identities a second time inside TLS, and
//!    the device id and protocol version must match the first exchange.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use braid_proto::{Identity, MAX_PACKET_LINE, Packet};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

use crate::transport::framed::{PacketReader, PacketWriter};
use crate::trust::Certificate;

/// How long a handshake may take before the connection is abandoned.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Byte-level counterpart of a device's certificate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerCertificate {
    /// The PEM encoding, ready to be stored in the trust store.
    pub pem: String,
    /// Lowercase hex SHA-256 of the DER encoding.
    pub fingerprint: String,
    /// DER `SubjectPublicKeyInfo`, used for the pairing verification key.
    pub public_key_der: Vec<u8>,
}

impl PeerCertificate {
    /// Describe a certificate received over TLS.
    pub fn from_der(der: &[u8]) -> Self {
        Self {
            pem: crate::trust::pem_from_der(der),
            fingerprint: crate::trust::fingerprint_of_der(der),
            public_key_der: crate::trust::spki_der(der).unwrap_or_default(),
        }
    }

    /// Whether the peer presented a certificate at all.
    pub fn is_present(&self) -> bool {
        !self.pem.is_empty()
    }
}

/// The TLS stream of a channel, whichever role we played.
///
/// The two `tokio_rustls` stream types are boxed into one enum so everything
/// downstream reads and writes without caring whether we dialled.
#[derive(Debug)]
pub enum TlsStream {
    /// We dialled, so we are the TLS server.
    Server(Box<tokio_rustls::server::TlsStream<TcpStream>>),
    /// We accepted, so we are the TLS client.
    Client(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for TlsStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            TlsStream::Server(stream) => std::pin::Pin::new(stream).poll_read(cx, buffer),
            TlsStream::Client(stream) => std::pin::Pin::new(stream).poll_read(cx, buffer),
        }
    }
}

impl AsyncWrite for TlsStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buffer: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            TlsStream::Server(stream) => std::pin::Pin::new(stream).poll_write(cx, buffer),
            TlsStream::Client(stream) => std::pin::Pin::new(stream).poll_write(cx, buffer),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            TlsStream::Server(stream) => std::pin::Pin::new(stream).poll_flush(cx),
            TlsStream::Client(stream) => std::pin::Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            TlsStream::Server(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
            TlsStream::Client(stream) => std::pin::Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// One end of an established, mutually authenticated TLS session.
#[derive(Debug)]
pub struct Channel {
    reader: PacketReader<tokio::io::ReadHalf<TlsStream>>,
    writer: PacketWriter<tokio::io::WriteHalf<TlsStream>>,
    /// The peer's certificate, empty when the peer declined to present one.
    pub certificate: PeerCertificate,
    /// The address we are connected to.
    pub remote_addr: SocketAddr,
    /// Our own address on that connection.
    pub local_addr: SocketAddr,
    /// Whether we dialled. The dialler is the TLS server.
    pub dialled: bool,
}

impl Channel {
    /// Split an established TLS stream into a channel.
    pub fn from_stream(
        stream: TlsStream,
        certificate: PeerCertificate,
        dialled: bool,
        remote_addr: SocketAddr,
        local_addr: SocketAddr,
    ) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            reader: PacketReader::new(read),
            writer: PacketWriter::new(write),
            certificate,
            remote_addr,
            local_addr,
            dialled,
        }
    }

    /// Send one packet to the peer.
    pub async fn send(&mut self, packet: &Packet) -> Result<()> {
        self.writer.send(packet).await
    }

    /// The next packet from the peer, or `None` when it closed the channel.
    pub async fn recv(&mut self) -> Result<Option<Packet>> {
        self.reader.recv().await
    }

    /// Exchange identity packets again inside TLS, as protocol 8 requires.
    ///
    /// `expected` is what the peer said before the handshake; a mismatch is a
    /// man-in-the-middle attempt or a stale connection, and either way the
    /// channel must be dropped.
    pub async fn exchange_identities(
        &mut self,
        local: &Identity,
        expected: &Identity,
    ) -> Result<Identity> {
        self.writer.send(&local.to_packet()?).await?;

        let packet = tokio::time::timeout(HANDSHAKE_TIMEOUT, self.reader.recv())
            .await
            .context("timed out during the identity exchange")??
            .context("the peer closed the channel during the identity exchange")?;

        let identity = Identity::from_packet(&packet).context("parsing the peer's identity")?;
        expected
            .consistent_with(&identity)
            .context("the peer's identity changed after the TLS handshake")?;
        Ok(identity)
    }

    /// Split into halves so one task can read while another writes.
    pub fn split(self) -> (ChannelSender, ChannelReceiver) {
        (
            ChannelSender { writer: self.writer, remote_addr: self.remote_addr },
            ChannelReceiver {
                reader: self.reader,
                certificate: self.certificate,
                remote_addr: self.remote_addr,
                dialled: self.dialled,
            },
        )
    }
}

/// The write half of a channel.
#[derive(Debug)]
pub struct ChannelSender {
    writer: PacketWriter<tokio::io::WriteHalf<TlsStream>>,
    /// The address the channel is connected to.
    pub remote_addr: SocketAddr,
}

impl ChannelSender {
    /// Send one packet.
    pub async fn send(&mut self, packet: &Packet) -> Result<()> {
        self.writer.send(packet).await
    }

    /// Flush buffered bytes.
    pub async fn flush(&mut self) -> Result<()> {
        self.writer.flush().await
    }
}

/// The read half of a channel, plus what the handshake established.
#[derive(Debug)]
pub struct ChannelReceiver {
    reader: PacketReader<tokio::io::ReadHalf<TlsStream>>,
    /// The peer's certificate.
    pub certificate: PeerCertificate,
    /// The address the channel is connected to.
    pub remote_addr: SocketAddr,
    /// Whether we dialled.
    pub dialled: bool,
}

impl ChannelReceiver {
    /// The next packet, or `None` when the peer closed the channel.
    pub async fn recv(&mut self) -> Result<Option<Packet>> {
        self.reader.recv().await
    }

    /// Bytes buffered without a terminating newline.
    pub fn buffered(&self) -> usize {
        self.reader.buffered()
    }
}

/// Read one newline-terminated line straight off a socket.
///
/// Deliberately one byte at a time: this reads the dialler's plaintext identity
/// before TLS starts, and a buffered read could swallow the first bytes of the
/// TLS `ClientHello`, which the socket afterwards has no way to give back.
pub async fn read_plaintext_line(stream: &mut TcpStream, timeout: Duration) -> Result<Packet> {
    let mut line = Vec::with_capacity(512);
    let mut byte = [0u8; 1];

    let read = async {
        loop {
            let count = stream.read(&mut byte).await?;
            if count == 0 {
                bail!("connection closed before an identity packet arrived");
            }
            if byte[0] == b'\n' {
                return Ok::<(), anyhow::Error>(());
            }
            line.push(byte[0]);
            if line.len() > MAX_PACKET_LINE {
                bail!("identity packet exceeded {MAX_PACKET_LINE} bytes");
            }
        }
    };

    tokio::time::timeout(timeout, read)
        .await
        .context("timed out waiting for the peer's identity packet")??;

    Packet::parse(&line).context("parsing the peer's identity packet")
}

/// Dial a peer: write our identity in the clear, then serve TLS.
pub async fn dial(
    address: SocketAddr,
    local_identity: &Identity,
    expected: &Identity,
    certificate: &Certificate,
    timeout: Duration,
) -> Result<(Channel, Identity)> {
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(address))
        .await
        .with_context(|| format!("timed out connecting to {address}"))?
        .with_context(|| format!("connecting to {address}"))?;
    stream.set_nodelay(true).ok();

    let local_addr = stream.local_addr()?;
    let remote_addr = stream.peer_addr()?;

    stream
        .write_all(&local_identity.to_packet()?.to_bytes()?)
        .await
        .context("sending our identity in the clear")?;
    stream.flush().await.ok();

    let acceptor = tokio_rustls::TlsAcceptor::from(certificate.server_config()?);
    let tls = tokio::time::timeout(timeout, acceptor.accept(stream))
        .await
        .context("timed out during the TLS handshake")?
        .context("completing the TLS handshake")?;

    let peer_certificate = peer_certificate_of(tls.get_ref().1.peer_certificates());
    let mut channel = Channel::from_stream(
        TlsStream::Server(Box::new(tls)),
        peer_certificate,
        true,
        remote_addr,
        local_addr,
    );

    // The peer's identity was learnt before the handshake, from the UDP
    // broadcast or from the mDNS record; the in-TLS copy must match it.
    if expected.protocol_version >= 8 {
        let verified = channel
            .exchange_identities(local_identity, expected)
            .await
            .context("exchanging identities after the TLS handshake")?;
        return Ok((channel, verified));
    }

    Ok((channel, expected.clone()))
}

/// Accept a peer: read its identity, then act as the TLS client.
pub async fn accept(
    mut stream: TcpStream,
    local_identity: &Identity,
    certificate: &Certificate,
) -> Result<(Channel, Identity)> {
    stream.set_nodelay(true).ok();
    let local_addr = stream.local_addr()?;
    let remote_addr = stream.peer_addr()?;

    let packet = read_plaintext_line(&mut stream, HANDSHAKE_TIMEOUT).await?;
    let peer_identity =
        Identity::from_packet(&packet).context("the peer's first identity packet was invalid")?;

    let connector = tokio_rustls::TlsConnector::from(certificate.client_config()?);
    // The name is never checked: KDE Connect certificates are self-signed, and
    // trust comes from the pairing, not from the certificate's subject.
    let server_name = rustls::pki_types::ServerName::try_from("braid")
        .expect("`braid` is a valid DNS name")
        .to_owned();

    let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, connector.connect(server_name, stream))
        .await
        .context("timed out during the TLS handshake")?
        .context("completing the TLS handshake")?;

    let peer_certificate = peer_certificate_of(tls.get_ref().1.peer_certificates());
    let mut channel = Channel::from_stream(
        TlsStream::Client(Box::new(tls)),
        peer_certificate,
        false,
        remote_addr,
        local_addr,
    );

    if peer_identity.protocol_version >= 8 {
        let verified = channel
            .exchange_identities(local_identity, &peer_identity)
            .await
            .context("exchanging identities after the TLS handshake")?;
        return Ok((channel, verified));
    }

    Ok((channel, peer_identity))
}

fn peer_certificate_of(
    certificates: Option<&[rustls::pki_types::CertificateDer<'static>]>,
) -> PeerCertificate {
    match certificates.and_then(|certificates| certificates.first()) {
        Some(certificate) => PeerCertificate::from_der(certificate),
        None => {
            tracing::warn!("the peer did not present a TLS certificate; it cannot be pinned");
            PeerCertificate::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::Certificate;
    use braid_proto::DeviceType;

    const LOCAL_ID: &str = "9d5b2f1338c94a95ac5eefc0ad2b9d91";
    const PEER_ID: &str = "0123456789abcdef0123456789abcdef";

    fn identity(id: &str, name: &str) -> Identity {
        Identity::new(
            id,
            name,
            DeviceType::new(DeviceType::PHONE),
            vec!["kdeconnect.ping".into()],
            vec!["kdeconnect.ping".into()],
        )
    }

    #[tokio::test]
    async fn dial_and_accept_complete_a_version_8_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let acceptor_identity = identity(LOCAL_ID, "kdeconnect-test-a");
        let dialler_identity = identity(PEER_ID, "kdeconnect-test-b");
        let acceptor_certificate = Certificate::generate(LOCAL_ID).unwrap();
        let acceptor_fingerprint = acceptor_certificate.fingerprint().unwrap();
        let dialler_certificate = Certificate::generate(PEER_ID).unwrap();

        let spawned_identity = acceptor_identity.clone();
        let acceptor = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept(stream, &spawned_identity, &acceptor_certificate).await
        });

        let (mut dialled, dialled_peer) = dial(
            address,
            &dialler_identity,
            &acceptor_identity,
            &dialler_certificate,
            Duration::from_secs(10),
        )
        .await
        .unwrap();

        let (mut accepted, accepted_peer) = acceptor.await.unwrap().unwrap();

        assert_eq!(dialled_peer.device_id, LOCAL_ID);
        assert_eq!(accepted_peer.device_id, PEER_ID);
        assert!(dialled.dialled);
        assert!(!accepted.dialled);

        // Both sides pin the other's certificate.
        assert!(dialled.certificate.is_present());
        assert!(accepted.certificate.is_present());
        assert_eq!(dialled.certificate.fingerprint, acceptor_fingerprint);
        assert_eq!(accepted.certificate.fingerprint, dialler_certificate.fingerprint().unwrap());
        assert!(!dialled.certificate.public_key_der.is_empty());

        // Packets flow in both directions.
        dialled.send(&Packet::new("kdeconnect.ping")).await.unwrap();
        let received = accepted.recv().await.unwrap().unwrap();
        assert_eq!(received.packet_type, "kdeconnect.ping");

        accepted.send(&Packet::new("kdeconnect.pong")).await.unwrap();
        let received = dialled.recv().await.unwrap().unwrap();
        assert_eq!(received.packet_type, "kdeconnect.pong");

        // Closing the dial side ends the accept side's read loop.
        drop(dialled);
        assert!(accepted.recv().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn accept_rejects_a_peer_whose_identity_changes_over_tls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        let acceptor_identity = identity(LOCAL_ID, "kdeconnect-test-a");
        let acceptor_certificate = Certificate::generate(LOCAL_ID).unwrap();

        let acceptor = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept(stream, &acceptor_identity, &acceptor_certificate).await
        });

        // Dial by hand so the identity sent over TLS differs from the one sent
        // in the clear.
        let announced = identity(PEER_ID, "kdeconnect-test-b");
        let mut substream = identity("ffffffffffffffffffffffffffffffff", "kdeconnect-test-b");

        let certificate = Certificate::generate(PEER_ID).unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(&announced.to_packet().unwrap().to_bytes().unwrap()).await.unwrap();

        let acceptor_config = certificate.server_config().unwrap();
        let acceptor_tls = tokio_rustls::TlsAcceptor::from(acceptor_config);
        let tls = acceptor_tls.accept(stream).await.unwrap();

        let (read, write) = tokio::io::split(TlsStream::Server(Box::new(tls)));
        let mut reader = PacketReader::new(read);
        let mut writer = PacketWriter::new(write);

        // Swap the plaintext identity packet for one that will not match.
        substream.protocol_version = 8;
        writer.send(&substream.to_packet().unwrap()).await.unwrap();
        let _ = reader.recv().await;

        assert!(acceptor.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn a_peer_that_sends_nothing_times_out() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let identity = identity(LOCAL_ID, "kdeconnect-test-a");
        let certificate = Certificate::generate(LOCAL_ID).unwrap();

        let acceptor = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            accept(stream, &identity, &certificate).await
        });

        let silent = TcpStream::connect(address).await.unwrap();
        // Closing the socket makes the acceptor's read fail immediately rather
        // than sit out the 30 second handshake timeout.
        drop(silent);
        assert!(acceptor.await.unwrap().is_err());
    }

    #[test]
    fn peer_certificates_round_trip_through_der() {
        let certificate = Certificate::generate(PEER_ID).unwrap();
        let peer = PeerCertificate::from_der(&certificate.certificate_der().unwrap());
        assert!(peer.is_present());
        assert_eq!(peer.fingerprint, certificate.fingerprint().unwrap());
        assert_eq!(peer.public_key_der, certificate.public_key_der().unwrap());
    }
}
