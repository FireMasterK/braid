//! The state braid keeps about one remote device.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use anyhow::{Result, bail};
use braid_proto::{Identity, Packet, Pair, now_ms};
use crossfire::{MAsyncTx, mpsc};
use tokio::sync::RwLock;

use crate::pairing::{PairState, VerificationKey};
use crate::transport::PeerCertificate;

/// Where a device is in its connection lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceState {
    /// Not connected.
    #[default]
    Disconnected,
    /// A handshake is in progress.
    Connecting,
    /// Connected to the peer.
    Connected,
}

impl DeviceState {
    /// The name used for a device's connection state in snapshots.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
        }
    }
}

/// A packet bound for a connected peer.
///
/// Sending goes through a queue rather than a lock so a plugin that is called
/// from the read loop can answer without deadlocking against it.
#[derive(Debug, Clone)]
pub struct PacketSender {
    queue: MAsyncTx<mpsc::Array<Packet>>,
    /// Identifies this particular write queue.
    ///
    /// Crossfire channels cannot be compared by identity, and the session
    /// cleanup needs to know whether a newer connection has replaced the one
    /// it owns. The id is created with the queue and carried by every sender
    /// cloned from it.
    connection: u64,
}

/// The next connection id. Ids only need to be unique within a process.
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

impl PacketSender {
    /// Wrap the queue feeding this connection's write loop.
    pub fn new(queue: MAsyncTx<mpsc::Array<Packet>>) -> Self {
        Self::with_connection(queue, NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed))
    }

    /// Rebuild a sender for a queue whose connection id is already known.
    pub fn with_connection(queue: MAsyncTx<mpsc::Array<Packet>>, connection: u64) -> Self {
        Self { queue, connection }
    }

    /// Queue a packet for the peer.
    pub async fn send(&self, packet: Packet) -> Result<()> {
        self.queue.send(packet).await.map_err(|_| anyhow::anyhow!("the connection has closed"))
    }

    /// The id shared by every sender for this connection.
    pub fn connection_id(&self) -> u64 {
        self.connection
    }

    /// Whether two senders feed the same connection's queue.
    pub fn same_channel(&self, other: &Self) -> bool {
        self.connection == other.connection
    }
}

/// A device braid has seen, whether or not it is connected.
#[derive(Debug)]
pub struct RemoteDevice {
    identity: RwLock<Identity>,
    certificate: RwLock<PeerCertificate>,
    state: RwLock<DeviceState>,
    pairing: RwLock<PairState>,
    /// The initiator's timestamp for the pairing attempt in flight.
    pairing_timestamp: RwLock<Option<i64>>,
    verification_key: RwLock<Option<VerificationKey>>,
    sender: RwLock<Option<PacketSender>>,
    address: RwLock<Option<SocketAddr>>,
    last_seen: AtomicI64,
    /// Whether the stored certificate matched the one presented this session.
    certificate_verified: RwLock<bool>,
}

impl RemoteDevice {
    /// Describe a device from its identity packet.
    pub fn new(identity: Identity, certificate: PeerCertificate) -> Self {
        Self {
            identity: RwLock::new(identity),
            certificate: RwLock::new(certificate),
            state: RwLock::new(DeviceState::Disconnected),
            pairing: RwLock::new(PairState::Unpaired),
            pairing_timestamp: RwLock::new(None),
            verification_key: RwLock::new(None),
            sender: RwLock::new(None),
            address: RwLock::new(None),
            last_seen: AtomicI64::new(0),
            certificate_verified: RwLock::new(true),
        }
    }

    /// The device id.
    pub async fn id(&self) -> String {
        self.identity.read().await.device_id.clone()
    }

    /// The device name.
    pub async fn name(&self) -> String {
        self.identity.read().await.device_name.clone()
    }

    /// A copy of the peer's identity.
    pub async fn identity(&self) -> Identity {
        self.identity.read().await.clone()
    }

    /// Replace the identity, for example once the in-TLS copy is verified.
    pub async fn set_identity(&self, identity: Identity) {
        *self.identity.write().await = identity;
    }

    /// The peer's certificate.
    pub async fn certificate(&self) -> PeerCertificate {
        self.certificate.read().await.clone()
    }

    /// Record the certificate this session presented.
    pub async fn set_certificate(&self, certificate: PeerCertificate) {
        *self.certificate.write().await = certificate;
    }

    /// Whether the certificate matched the one recorded at pairing time.
    pub async fn certificate_verified(&self) -> bool {
        *self.certificate_verified.read().await
    }

    /// Mark the certificate as changed, which unpairs the device.
    pub async fn set_certificate_verified(&self, verified: bool) {
        *self.certificate_verified.write().await = verified;
    }

    /// The current connection state.
    pub async fn state(&self) -> DeviceState {
        *self.state.read().await
    }

    /// Update the connection state and stamp the last-seen time.
    pub async fn set_state(&self, state: DeviceState) {
        *self.state.write().await = state;
        if state != DeviceState::Disconnected {
            self.last_seen.store(now_ms(), Ordering::Relaxed);
        }
    }

    /// The pairing state.
    pub async fn pairing(&self) -> PairState {
        *self.pairing.read().await
    }

    /// Update the pairing state.
    ///
    /// Pairing is remembered independently of the connection: a paired device
    /// loaded from the trust store stays disconnected until a session is
    /// established.
    pub async fn set_pairing(&self, state: PairState) {
        *self.pairing.write().await = state;
    }

    /// The timestamp that seeds the verification key.
    pub async fn pairing_timestamp(&self) -> Option<i64> {
        *self.pairing_timestamp.read().await
    }

    /// Record the timestamp that seeds the verification key.
    pub async fn set_pairing_timestamp(&self, timestamp: Option<i64>) {
        *self.pairing_timestamp.write().await = timestamp;
    }

    /// The key the user compares on both screens.
    pub async fn verification_key(&self) -> Option<VerificationKey> {
        self.verification_key.read().await.clone()
    }

    /// Record the verification key for an in-flight pairing.
    pub async fn set_verification_key(&self, key: Option<VerificationKey>) {
        *self.verification_key.write().await = key;
    }

    /// Whether the device is connected right now.
    pub async fn is_connected(&self) -> bool {
        *self.state.read().await != DeviceState::Disconnected
    }

    /// Whether the device has completed pairing.
    pub async fn is_paired(&self) -> bool {
        self.pairing.read().await.is_paired()
    }

    /// Where the device was last reachable.
    pub async fn address(&self) -> Option<SocketAddr> {
        *self.address.read().await
    }

    /// Record where the device is reachable.
    pub async fn set_address(&self, address: Option<SocketAddr>) {
        *self.address.write().await = address;
    }

    /// Set the last-seen timestamp, used when loading remembered devices.
    pub fn set_last_seen(&self, timestamp_ms: i64) {
        self.last_seen.store(timestamp_ms, Ordering::Relaxed);
    }

    /// Unix milliseconds of the last successful connection.
    pub fn last_seen(&self) -> i64 {
        self.last_seen.load(Ordering::Relaxed)
    }

    /// Attach the live connection's send queue.
    pub async fn set_sender(&self, sender: Option<PacketSender>) {
        *self.sender.write().await = sender;
    }

    /// The live connection's send queue, when there is one.
    pub async fn packet_sender(&self) -> Option<PacketSender> {
        self.sender.read().await.clone()
    }

    /// Send a packet, failing when the device is not connected.
    pub async fn send(&self, packet: Packet) -> Result<()> {
        let sender = self.sender.read().await.clone();
        match sender {
            Some(sender) => sender.send(packet).await,
            None => bail!("the device is not connected"),
        }
    }

    /// Send a packet if the device is connected, ignoring it otherwise.
    pub async fn try_send(&self, packet: Packet) {
        if let Err(error) = self.send(packet).await {
            tracing::trace!(%error, "dropping a packet for a disconnected device");
        }
    }

    /// Send a `kdeconnect.pair` answer.
    pub async fn send_pair(&self, pair: bool) -> Result<()> {
        let packet = Packet::from_serializable("kdeconnect.pair", &Pair::request(pair))?;
        self.send(packet).await
    }

    /// Mark the device as disconnected and drop its send queue.
    pub async fn disconnect(&self) {
        *self.sender.write().await = None;
        *self.state.write().await = DeviceState::Disconnected;
    }

    /// Whether the peer advertised an incoming capability.
    pub async fn supports(&self, packet_type: &str) -> bool {
        self.identity.read().await.supports(packet_type)
    }

    /// The device type string, for the UI's icon.
    pub async fn device_type(&self) -> String {
        self.identity.read().await.device_type.as_str().to_string()
    }

    /// The number of capabilities the peer advertises.
    pub async fn capability_count(&self) -> usize {
        self.identity.read().await.incoming_capabilities.len()
    }

    /// Wrap in an `Arc`, which is how everything else holds it.
    pub fn shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use braid_proto::{DeviceType, Identity};

    fn device() -> RemoteDevice {
        RemoteDevice::new(
            Identity::new(
                "9d5b2f1338c94a95ac5eefc0ad2b9d91",
                "workstation",
                DeviceType::new(DeviceType::DESKTOP),
                vec!["kdeconnect.ping".into()],
                vec!["kdeconnect.ping".into()],
            ),
            PeerCertificate::default(),
        )
    }

    #[tokio::test]
    async fn reports_identity_and_capabilities() {
        let device = device();
        assert_eq!(device.id().await, "9d5b2f1338c94a95ac5eefc0ad2b9d91");
        assert_eq!(device.name().await, "workstation");
        assert_eq!(device.device_type().await, "desktop");
        assert!(device.supports("kdeconnect.ping").await);
        assert!(!device.supports("kdeconnect.sms.request").await);
        assert_eq!(device.capability_count().await, 1);
    }

    #[tokio::test]
    async fn state_follows_pairing_and_connection() {
        let device = device();
        assert_eq!(device.state().await, DeviceState::Disconnected);
        assert!(!device.is_connected().await);

        device.set_state(DeviceState::Connected).await;
        assert!(device.is_connected().await);
        assert!(device.last_seen() > 0);

        device.set_pairing(PairState::Paired).await;
        assert!(device.is_paired().await);
        assert_eq!(device.state().await, DeviceState::Connected);

        device.disconnect().await;
        assert_eq!(device.state().await, DeviceState::Disconnected);
        assert!(device.last_seen() > 0);

        // Loading a remembered pairing must not make an offline device look
        // connected; discovery uses that flag to decide whether to dial.
        device.set_pairing(PairState::Paired).await;
        assert!(device.is_paired().await);
        assert!(!device.is_connected().await);
        assert_eq!(device.state().await, DeviceState::Disconnected);
    }

    #[tokio::test]
    async fn sending_requires_a_live_connection() {
        let device = device();
        assert!(device.send(Packet::new("kdeconnect.ping")).await.is_err());
        device.try_send(Packet::new("kdeconnect.ping")).await;

        let (queue, packets) = mpsc::bounded_async(4);
        device.set_sender(Some(PacketSender::new(queue))).await;

        let device = Arc::new(device);
        let handle = tokio::spawn({
            let device = device.clone();
            async move { device.send(Packet::new("kdeconnect.ping")).await }
        });

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.ping");
        handle.await.unwrap().unwrap();

        drop(packets);
        assert!(device.send(Packet::new("kdeconnect.ping")).await.is_err());

        let (queue, _packets) = mpsc::bounded_async(1);
        device.set_sender(Some(PacketSender::new(queue))).await;
        device.disconnect().await;
        assert!(device.send(Packet::new("kdeconnect.ping")).await.is_err());
    }

    #[tokio::test]
    async fn tracks_the_verification_key() {
        let device = device();
        assert!(device.verification_key().await.is_none());
        device.set_verification_key(Some(VerificationKey::compute(b"a", b"b", 1, 8))).await;
        assert_eq!(device.verification_key().await.unwrap().as_str().len(), 8);
        device.set_verification_key(None).await;
        assert!(device.verification_key().await.is_none());
    }

    #[tokio::test]
    async fn address_and_certificate_are_replaceable() {
        let device = device();
        assert!(device.address().await.is_none());
        device.set_address(Some(SocketAddr::from(([192, 168, 1, 4], 1716)))).await;
        assert_eq!(device.address().await.unwrap(), SocketAddr::from(([192, 168, 1, 4], 1716)));

        assert!(device.certificate_verified().await);
        device.set_certificate_verified(false).await;
        assert!(!device.certificate_verified().await);
    }
}
