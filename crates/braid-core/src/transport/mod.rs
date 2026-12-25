//! Discovery, dialling and accepting connections.

mod channel;
pub mod discovery;
mod framed;
mod lan;

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use braid_proto::Identity;
use crossfire::{AsyncRx, MAsyncRx, MAsyncTx, mpmc, mpsc};
use tokio::sync::watch;

use crate::trust::Certificate;

pub use channel::{
    Channel, ChannelReceiver, ChannelSender, HANDSHAKE_TIMEOUT, PeerCertificate, TlsStream, accept,
    dial, read_plaintext_line,
};
pub use discovery::{
    BROADCAST_INTERVAL, DiscoveredPeer, Discovery, DiscoveryEvent, MDNS_SERVICE_TYPE,
};
pub use framed::{PacketReader, PacketWriter};
pub use lan::LanListener;

/// Everything the device manager needs to react to.
#[derive(Debug)]
pub enum TransportEvent {
    /// A peer announced itself and can be dialled.
    Peer(Box<DiscoveredPeer>),
    /// A peer dialled us and the handshake completed.
    Inbound {
        /// The established channel.
        channel: Box<Channel>,
        /// The identity established by the handshake.
        identity: Box<Identity>,
    },
    /// A peer's announcement looked wrong; the manager logs and moves on.
    Rejected {
        /// Where the connection came from.
        address: SocketAddr,
        /// Why it was refused.
        reason: String,
    },
}

/// Owns discovery and the listener, and hands the manager one event stream.
#[derive(Debug)]
pub struct Transport {
    // MPMC for the same reason as the manager: this receiver lives in a struct
    // that is borrowed across awaits, so it must be `Sync`.
    events: MAsyncRx<mpmc::Array<TransportEvent>>,
    discovery: Discovery,
    identity: Identity,
    certificate: Certificate,
    listener: Arc<LanListener>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Transport {
    /// Bind the listener and start discovering.
    ///
    /// `port` is the TCP port to listen on; discovery always uses the protocol's
    /// UDP port.
    pub async fn start(identity: Identity, certificate: Certificate, port: u16) -> Result<Self> {
        let listener = Arc::new(LanListener::bind(port).await?);
        let tcp_port = listener.port();

        let (sender, events) = mpmc::bounded_async(128);
        let (shutdown, shutdown_rx) = watch::channel(false);

        let (discovery_sender, discovery_events) = mpsc::bounded_async(64);
        let discovery = Discovery::start(
            identity.clone(),
            tcp_port,
            crate::config::DISCOVERY_PORT,
            discovery_sender,
        )
        .await?;

        let tasks = vec![
            spawn_discovery_forwarder(discovery_events, sender.clone()),
            spawn_listener_loop(
                listener.clone(),
                identity.clone(),
                certificate.clone(),
                sender,
                shutdown_rx,
            ),
        ];

        Ok(Self { events, discovery, identity, certificate, listener, shutdown, tasks })
    }

    /// The port peers should connect to.
    pub fn tcp_port(&self) -> u16 {
        self.listener.port()
    }

    /// This device's announced identity, including the TCP port.
    pub fn identity(&self) -> &Identity {
        self.discovery.identity()
    }

    /// The certificate used for this device's side of every handshake.
    pub fn certificate(&self) -> &Certificate {
        &self.certificate
    }

    /// The next transport event.
    pub async fn next(&mut self) -> Option<TransportEvent> {
        self.events.recv().await.ok()
    }

    /// Announce ourselves immediately rather than waiting for the next tick.
    pub async fn announce(&self) -> Result<()> {
        self.discovery.broadcast().await
    }

    /// Announce ourselves to one address, for a caller that already knows
    /// where the peer is.
    pub async fn announce_to(&self, address: SocketAddr) -> Result<()> {
        self.discovery.broadcast_to(address).await
    }

    /// Start or stop announcing this device on the network.
    ///
    /// Connected peers stay connected; turning announcements off only stops new
    /// peers from finding us and stops us from answering DNS-SD lookups.
    pub async fn set_announcing(&self, announcing: bool) -> Result<()> {
        self.discovery.set_announcing(announcing).await
    }

    /// Dial a discovered peer.
    pub async fn dial(&self, peer: &DiscoveredPeer) -> Result<(Channel, Identity)> {
        let port = peer.identity.tcp_port.unwrap_or(crate::config::DEFAULT_LISTEN_PORT);
        let address = SocketAddr::new(peer.address.ip(), port);

        channel::dial(address, &self.identity, &peer.identity, &self.certificate, HANDSHAKE_TIMEOUT)
            .await
    }

    /// Stop listening and discovering.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.discovery.shutdown().await;
    }
}

fn spawn_discovery_forwarder(
    events: AsyncRx<mpsc::Array<DiscoveryEvent>>,
    sender: MAsyncTx<mpmc::Array<TransportEvent>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            let DiscoveryEvent::Seen(peer) = event;
            if sender.send(TransportEvent::Peer(peer)).await.is_err() {
                break;
            }
        }
    })
}

fn spawn_listener_loop(
    listener: Arc<LanListener>,
    identity: Identity,
    certificate: Certificate,
    sender: MAsyncTx<mpmc::Array<TransportEvent>>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = shutdown.changed() => break,
                accepted = listener.accept() => accepted,
            };

            let stream = match accepted {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::debug!(%error, "accepting a connection failed");
                    continue;
                }
            };

            let address = match stream.peer_addr() {
                Ok(address) => address,
                Err(error) => {
                    tracing::debug!(%error, "the accepted connection has no peer address");
                    continue;
                }
            };

            // Each handshake runs on its own task so one slow or hostile peer
            // cannot stop us accepting anyone else.
            let sender = sender.clone();
            let identity = identity.clone();
            let certificate = certificate.clone();
            tokio::spawn(async move {
                match channel::accept(stream, &identity, &certificate).await {
                    Ok((channel, peer_identity)) => {
                        let _ = sender
                            .send(TransportEvent::Inbound {
                                channel: Box::new(channel),
                                identity: Box::new(peer_identity),
                            })
                            .await;
                    }
                    Err(error) => {
                        tracing::info!(%error, %address, "refusing an inbound connection");
                        let _ = sender
                            .send(TransportEvent::Rejected { address, reason: error.to_string() })
                            .await;
                    }
                }
            });
        }
    })
}

/// Answer a peer's connection attempt with a route-aware error message.
pub fn describe_connection_error(error: &anyhow::Error) -> String {
    let mut message = error.to_string();
    for cause in error.chain().skip(1) {
        message.push_str(": ");
        message.push_str(&cause.to_string());
    }
    message
}

/// Wrap an error with the address it happened at, for logs and D-Bus replies.
pub fn with_address(address: SocketAddr, result: Result<()>) -> Result<()> {
    result.with_context(|| format!("while talking to {address}"))
}
