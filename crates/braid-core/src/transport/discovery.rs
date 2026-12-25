//! Finding other devices.
//!
//! Two mechanisms run in parallel:
//!
//! * A UDP listener and periodic broadcast on port 1716. Each datagram is a
//!   complete identity packet, so the receiver learns the device id, its
//!   capabilities and the TCP port to connect to in one message. The packet has
//!   no source address field, so the datagram's sender is used.
//! * DNS-SD for `_kdeconnect._udp`, which is what makes discovery work on
//!   networks that filter broadcast traffic. The TXT record carries `id`,
//!   `name`, `type` and `protocol`; the SRV record carries the TCP port.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use braid_proto::{Identity, PROTOCOL_VERSION, Packet};
use crossfire::{MAsyncTx, mpsc};
use tokio::net::UdpSocket;

/// The DNS-SD service type for KDE Connect.
pub const MDNS_SERVICE_TYPE: &str = "_kdeconnect._udp.local.";

/// How often the identity packet is broadcast.
///
/// Short enough that a device joining the network is seen promptly, long enough
/// not to be noise: peers broadcast on a similar cadence.
pub const BROADCAST_INTERVAL: Duration = Duration::from_secs(60);

/// The largest identity packet we will read from a datagram.
const MAX_DATAGRAM: usize = 64 * 1024;

/// A device that has announced itself.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredPeer {
    /// The peer's identity packet.
    pub identity: Identity,
    /// Where to reach it: the datagram's source, or the DNS-SD address.
    pub address: SocketAddr,
    /// Whether the peer was found over DNS-SD rather than UDP.
    pub via_mdns: bool,
}

/// Events produced by [`Discovery`].
#[derive(Debug, Clone, PartialEq)]
pub enum DiscoveryEvent {
    /// A peer announced itself and should be dialled.
    Seen(Box<DiscoveredPeer>),
}

/// UDP broadcast and DNS-SD discovery.
pub struct Discovery {
    socket: Arc<UdpSocket>,
    identity: Identity,
    port: u16,
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Whether announcements and the DNS-SD record are currently published.
    announcing: Arc<AtomicBool>,
    mdns: Option<mdns::Registration>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl std::fmt::Debug for Discovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `ServiceDaemon` has no `Debug` implementation.
        f.debug_struct("Discovery")
            .field("identity", &self.identity.device_id)
            .field("port", &self.port)
            .field("announcing", &self.announcing.load(Ordering::Relaxed))
            .field("mdns", &self.mdns.is_some())
            .field("tasks", &self.tasks.len())
            .finish()
    }
}

impl Discovery {
    /// Start discovery, announcing `identity` and reporting peers to `sender`.
    ///
    /// `tcp_port` is this device's listener port, which is advertised so peers
    /// know where to connect; `port` is the UDP port to listen on, normally
    /// [`DISCOVERY_PORT`].
    pub async fn start(
        mut identity: Identity,
        tcp_port: u16,
        port: u16,
        sender: MAsyncTx<mpsc::Array<DiscoveryEvent>>,
    ) -> Result<Self> {
        identity.tcp_port = Some(tcp_port);

        let socket = bind_listener(port).await?;
        // Port 0 means "let the kernel choose", so report what we actually got.
        let port = socket.local_addr()?.port();
        let socket = Arc::new(socket);
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let announcing = Arc::new(AtomicBool::new(true));

        let tasks = vec![
            spawn_datagram_loop(
                socket.clone(),
                identity.device_id.clone(),
                sender.clone(),
                shutdown_rx.clone(),
            ),
            spawn_broadcast_loop(
                socket.clone(),
                identity.clone(),
                port,
                announcing.clone(),
                shutdown_rx,
            ),
        ];

        let mdns = match crate::transport::discovery::mdns::start(&identity, tcp_port, sender).await
        {
            Ok(daemon) => Some(daemon),
            Err(error) => {
                // DNS-SD needs avahi's socket and a working multicast route;
                // UDP broadcast alone is enough to find peers on most networks.
                tracing::info!(%error, "DNS-SD discovery unavailable, using UDP broadcast only");
                None
            }
        };

        Ok(Self { socket, identity, port, shutdown, announcing, mdns, tasks })
    }

    /// The identity packet this device announces.
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The port the announcement socket is bound to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Whether this device is announcing itself.
    pub fn is_announcing(&self) -> bool {
        self.announcing.load(Ordering::Relaxed)
    }

    /// Publish or withdraw this device's announcements and DNS-SD record.
    ///
    /// Both mechanisms are switched together: withdrawing only one would leave
    /// us visible to whichever peers happened to use the other.
    pub async fn set_announcing(&self, announcing: bool) -> Result<()> {
        let was = self.announcing.swap(announcing, Ordering::Relaxed);
        if let Some(mdns) = &self.mdns {
            mdns.set_registered(announcing)?;
        }
        if announcing && !was {
            self.broadcast().await?;
        }
        tracing::debug!(announcing, "discovery announcements updated");
        Ok(())
    }

    /// Broadcast this device's identity to the local network.
    pub async fn broadcast(&self) -> Result<()> {
        self.broadcast_to(SocketAddr::from((Ipv4Addr::BROADCAST, self.port))).await
    }

    /// Send this device's identity to one address.
    pub async fn broadcast_to(&self, address: SocketAddr) -> Result<()> {
        let bytes = self.identity.to_packet()?.to_bytes()?;
        self.socket
            .send_to(&bytes, address)
            .await
            .with_context(|| format!("announcing ourselves to {address}"))?;
        Ok(())
    }

    /// Stop discovery and release the port.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        if let Some(mdns) = self.mdns.take() {
            mdns.shutdown();
        }
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

/// Bind the announcement socket.
///
/// `SO_REUSEADDR` is required because the KDE Connect spec fixes the port and
/// more than one client may be running while the user tries braid out;
/// only the first to bind receives, but all of them can start.
async fn bind_listener(port: u16) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))
        .context("creating the discovery socket")?;
    socket.set_reuse_address(true).context("enabling SO_REUSEADDR")?;
    socket.set_broadcast(true).context("enabling SO_BROADCAST")?;

    let address: SocketAddr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    socket.bind(&address.into()).with_context(|| format!("binding the discovery port {port}"))?;

    let socket: std::net::UdpSocket = socket.into();
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket)?)
}

fn spawn_datagram_loop(
    socket: Arc<UdpSocket>,
    own_id: String,
    events: MAsyncTx<mpsc::Array<DiscoveryEvent>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = vec![0u8; MAX_DATAGRAM];
        loop {
            let received = tokio::select! {
                _ = shutdown.changed() => break,
                received = socket.recv_from(&mut buffer) => received,
            };

            let (count, address) = match received {
                Ok(received) => received,
                Err(error) => {
                    tracing::debug!(%error, "discovery socket read failed");
                    continue;
                }
            };

            match peer_from_datagram(&buffer[..count], &own_id, address) {
                Ok(Some(peer)) => {
                    if events.send(DiscoveryEvent::Seen(Box::new(peer))).await.is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%error, %address, "ignoring an unusable discovery datagram");
                }
            }
        }
    })
}

/// Turn one datagram into a peer, dropping our own broadcasts.
pub fn peer_from_datagram(
    datagram: &[u8],
    own_id: &str,
    address: SocketAddr,
) -> Result<Option<DiscoveredPeer>> {
    let packet = Packet::parse(trim_trailing_whitespace(datagram))?;
    let identity = Identity::from_packet(&packet)?;

    if identity.device_id == own_id {
        return Ok(None);
    }
    if identity.protocol_version != PROTOCOL_VERSION {
        tracing::debug!(
            device = %identity.device_id,
            version = identity.protocol_version,
            "ignoring a peer that speaks a different protocol version"
        );
        return Ok(None);
    }

    Ok(Some(DiscoveredPeer { identity, address, via_mdns: false }))
}

/// Datagrams may carry a trailing newline, and some senders pad with spaces.
fn trim_trailing_whitespace(datagram: &[u8]) -> &[u8] {
    let mut end = datagram.len();
    while end > 0 && datagram[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &datagram[..end]
}

fn spawn_broadcast_loop(
    socket: Arc<UdpSocket>,
    identity: Identity,
    port: u16,
    announcing: Arc<AtomicBool>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(bytes) = identity.to_packet().and_then(|packet| packet.to_bytes()) else {
            return;
        };
        let broadcast = SocketAddr::from((Ipv4Addr::BROADCAST, port));

        let mut ticker = tokio::time::interval(BROADCAST_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = ticker.tick() => {
                    if !announcing.load(Ordering::Relaxed) {
                        continue;
                    }
                    if let Err(error) = socket.send_to(&bytes, broadcast).await {
                        tracing::debug!(%error, "broadcasting our identity failed");
                    }
                }
            }
        }
    })
}

/// DNS-SD registration and browsing, in its own module to keep the UDP path
/// readable.
mod mdns {
    use std::collections::HashMap;
    use std::net::SocketAddr;

    use anyhow::Context;
    use braid_proto::{
        DeviceType, Identity, PROTOCOL_VERSION, sanitize_device_name, validate_device_id,
    };
    use crossfire::{MAsyncTx, mpsc};
    use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};

    use super::{DiscoveredPeer, DiscoveryEvent, MDNS_SERVICE_TYPE, Result};

    /// The DNS-SD registration, kept so it can be withdrawn and restored.
    pub struct Registration {
        daemon: ServiceDaemon,
        service: ServiceInfo,
    }

    impl Registration {
        /// Publish or withdraw this device's DNS-SD record.
        pub fn set_registered(&self, registered: bool) -> Result<()> {
            if registered {
                self.daemon
                    .register(self.service.clone())
                    .context("registering braid over DNS-SD")?;
            } else if let Err(error) = self.daemon.unregister(self.service.get_fullname()) {
                // An already-absent record is the state we wanted anyway.
                tracing::debug!(%error, "withdrawing the DNS-SD record");
            }
            Ok(())
        }

        /// Stop the daemon, which also removes the registration.
        pub fn shutdown(&self) {
            let _ = self.daemon.shutdown();
        }
    }

    /// Register this device and browse for peers.
    pub async fn start(
        identity: &Identity,
        tcp_port: u16,
        events: MAsyncTx<mpsc::Array<DiscoveryEvent>>,
    ) -> Result<Registration> {
        let own_id = identity.device_id.clone();
        let daemon = ServiceDaemon::new().context("starting the DNS-SD daemon")?;
        let service = record(identity, tcp_port)?;

        daemon.register(service.clone()).context("registering braid over DNS-SD")?;

        let receiver =
            daemon.browse(MDNS_SERVICE_TYPE).context("browsing for KDE Connect services")?;

        tokio::spawn(async move {
            while let Ok(event) = receiver.recv_async().await {
                let ServiceEvent::ServiceResolved(resolved) = event else {
                    continue;
                };
                let Some(peer) = peer_from_mdns(&resolved, &own_id) else {
                    continue;
                };
                if events.send(DiscoveryEvent::Seen(Box::new(peer))).await.is_err() {
                    break;
                }
            }
        });

        Ok(Registration { daemon, service })
    }

    /// Build this device's DNS-SD record.
    pub(super) fn record(identity: &Identity, tcp_port: u16) -> Result<ServiceInfo> {
        let mut properties = HashMap::new();
        properties.insert("id".to_string(), identity.device_id.clone());
        properties.insert("name".to_string(), identity.device_name.clone());
        properties.insert("type".to_string(), identity.device_type.as_str().to_string());
        properties.insert("protocol".to_string(), PROTOCOL_VERSION.to_string());

        // Let the DNS-SD daemon fill in this host's interface addresses. Using
        // the configured hostname is not enough: it commonly resolves to a
        // loopback alias, leaving the record with no address the peer can dial.
        ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name(identity),
            &format!("braid-{}.local.", &identity.device_id[..8.min(identity.device_id.len())]),
            (),
            tcp_port,
            properties,
        )
        .context("building the DNS-SD record")
        .map(ServiceInfo::enable_addr_auto)
    }

    /// The DNS-SD instance name. Device ids are unique, so use one.
    fn instance_name(identity: &Identity) -> String {
        let name = identity.device_name.trim();
        if name.is_empty() { identity.device_id.clone() } else { name.to_string() }
    }

    /// Build a peer from a resolved DNS-SD record.
    pub fn peer_from_mdns(resolved: &ResolvedService, own_id: &str) -> Option<DiscoveredPeer> {
        let device_id = resolved.get_property_val_str("id")?.to_string();
        if !validate_device_id(&device_id) {
            tracing::debug!(%device_id, "ignoring a DNS-SD record with an invalid id");
            return None;
        }
        // We browse our own service as well, and must not dial ourselves.
        if device_id == own_id {
            return None;
        }

        let device_name = resolved
            .get_property_val_str("name")
            .map(sanitize_device_name)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| resolved.get_fullname().to_string());

        let device_type =
            resolved.get_property_val_str("type").map(DeviceType::new).unwrap_or_default();

        let protocol_version = resolved
            .get_property_val_str("protocol")
            .and_then(|value| value.parse::<i32>().ok())
            .unwrap_or(PROTOCOL_VERSION);

        if protocol_version != PROTOCOL_VERSION {
            tracing::debug!(
                device = %device_id,
                version = protocol_version,
                "ignoring a DNS-SD peer that speaks a different protocol version"
            );
            return None;
        }

        // Prefer IPv4: the IPv6 address of a link-local peer needs a scope id
        // that DNS-SD does not give us in a form `SocketAddr` accepts.
        let Some(address) = resolved
            .get_addresses()
            .iter()
            .find(|address| address.is_ipv4())
            .or_else(|| resolved.get_addresses().iter().next())
            .map(|address| SocketAddr::new(address.to_ip_addr(), resolved.get_port()))
        else {
            tracing::debug!(device = %device_id, "ignoring a DNS-SD record without an address");
            return None;
        };

        let mut identity =
            Identity::new(device_id, device_name, device_type, Vec::new(), Vec::new());
        identity.protocol_version = protocol_version;
        identity.tcp_port = Some(resolved.get_port());

        Some(DiscoveredPeer { identity, address, via_mdns: true })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use braid_proto::DeviceType;
    use std::net::Ipv4Addr;

    const OWN_ID: &str = "9d5b2f1338c94a95ac5eefc0ad2b9d91";

    pub(super) fn identity(id: &str, name: &str) -> Identity {
        let mut identity = Identity::new(
            id,
            name,
            DeviceType::new(DeviceType::PHONE),
            vec!["kdeconnect.ping".into()],
            vec!["kdeconnect.ping".into()],
        );
        identity.tcp_port = Some(1716);
        identity
    }

    fn datagram(identity: &Identity) -> Vec<u8> {
        identity.to_packet().unwrap().to_bytes().unwrap()
    }

    #[test]
    fn parses_a_peers_broadcast() {
        let peer = identity("0123456789abcdef0123456789abcdef", "Pixel");
        let address = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 5), 1716));

        let discovered = peer_from_datagram(&datagram(&peer), OWN_ID, address).unwrap().unwrap();
        assert_eq!(discovered.identity.device_id, peer.device_id);
        assert_eq!(discovered.address, address);
        assert!(!discovered.via_mdns);
    }

    #[test]
    fn tolerates_a_trailing_newline() {
        let peer = identity("0123456789abcdef0123456789abcdef", "Pixel");
        let mut raw = datagram(&peer);
        raw.extend_from_slice(b"\n");

        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1716));
        assert!(peer_from_datagram(&raw, OWN_ID, address).unwrap().is_some());
    }

    #[test]
    fn ignores_our_own_broadcast() {
        let peer = identity(OWN_ID, "workstation");
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1716));
        assert!(peer_from_datagram(&datagram(&peer), OWN_ID, address).unwrap().is_none());
    }

    #[test]
    fn ignores_a_different_protocol_version() {
        let mut peer = identity("0123456789abcdef0123456789abcdef", "Pixel");
        peer.protocol_version = 7;
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1716));
        assert!(peer_from_datagram(&datagram(&peer), OWN_ID, address).unwrap().is_none());
    }

    #[test]
    fn rejects_a_datagram_that_is_not_an_identity() {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 1716));
        assert!(peer_from_datagram(b"hello", OWN_ID, address).is_err());
        assert!(
            peer_from_datagram(br#"{"id":1,"type":"kdeconnect.ping","body":{}}"#, OWN_ID, address)
                .is_err()
        );
    }

    #[tokio::test]
    async fn broadcasts_reach_a_listening_socket() {
        let identity = identity(OWN_ID, "workstation");
        let (sender, _events) = mpsc::bounded_async(8);
        let discovery = Discovery::start(identity, 1716, 0, sender).await.unwrap();

        let listener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();

        discovery.broadcast_to(address).await.unwrap();

        let mut buffer = vec![0u8; 4096];
        let (count, from) =
            tokio::time::timeout(Duration::from_secs(5), listener.recv_from(&mut buffer))
                .await
                .unwrap()
                .unwrap();

        let packet = Packet::parse(&buffer[..count]).unwrap();
        let announced = Identity::from_packet(&packet).unwrap();
        assert_eq!(announced.device_id, OWN_ID);
        assert_eq!(announced.tcp_port, Some(1716));
        assert_eq!(from.ip(), Ipv4Addr::LOCALHOST);

        discovery.shutdown().await;
    }

    #[tokio::test]
    async fn two_instances_discover_each_other() {
        let first_identity = identity(OWN_ID, "workstation");
        let second_identity = identity("0123456789abcdef0123456789abcdef", "Pixel");

        let (first_sender, first_events) = mpsc::bounded_async(8);
        let (second_sender, second_events) = mpsc::bounded_async(8);

        // Distinct ephemeral ports, because two sockets cannot share the
        // protocol port within one process without SO_REUSEPORT semantics.
        let first = Discovery::start(first_identity.clone(), 1716, 0, first_sender).await.unwrap();
        let second =
            Discovery::start(second_identity.clone(), 1716, 0, second_sender).await.unwrap();

        first
            .broadcast_to(SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), second.port()))
            .await
            .unwrap();
        second
            .broadcast_to(SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), first.port()))
            .await
            .unwrap();

        let DiscoveryEvent::Seen(peer) =
            tokio::time::timeout(Duration::from_secs(5), first_events.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(peer.identity.device_id, second_identity.device_id);

        let DiscoveryEvent::Seen(peer) =
            tokio::time::timeout(Duration::from_secs(5), second_events.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(peer.identity.device_id, first_identity.device_id);

        // Our own announcement must never be reported back to us, over either
        // transport. Other peers may still show up (DNS-SD resolves the second
        // instance), so drain for a moment and check what arrived.
        first
            .broadcast_to(SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), first.port()))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let Ok(Ok(DiscoveryEvent::Seen(peer))) =
                tokio::time::timeout(remaining, first_events.recv()).await
            else {
                break;
            };
            assert_ne!(peer.identity.device_id, first_identity.device_id);
        }

        first.shutdown().await;
        second.shutdown().await;
    }

    #[test]
    fn dns_sd_record_uses_automatic_addresses() {
        let service = mdns::record(&identity(OWN_ID, "workstation"), 1716).unwrap();
        assert!(service.is_addr_auto());
        assert_eq!(service.get_port(), 1716);
    }

    #[test]
    fn parses_a_resolved_dns_sd_record() {
        let peer = identity("0123456789abcdef0123456789abcdef", "Test Phone");
        let mut properties = std::collections::HashMap::new();
        properties.insert("id".to_string(), peer.device_id.clone());
        properties.insert("name".to_string(), peer.device_name.clone());
        properties.insert("type".to_string(), "phone".to_string());
        properties.insert("protocol".to_string(), PROTOCOL_VERSION.to_string());
        let info = mdns_sd::ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "Test Phone",
            "phone.local.",
            "192.168.1.20",
            1716u16,
            properties,
        )
        .unwrap();
        let discovered = mdns::peer_from_mdns(&info.as_resolved_service(), OWN_ID).unwrap();
        assert_eq!(discovered.identity.device_id, peer.device_id);
        assert_eq!(discovered.identity.device_name, "Test Phone");
        assert_eq!(discovered.identity.device_type.as_str(), "phone");
        assert_eq!(discovered.address, "192.168.1.20:1716".parse().unwrap());
        assert!(discovered.via_mdns);
    }
}
