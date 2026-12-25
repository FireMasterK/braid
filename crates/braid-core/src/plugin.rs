//! The plugin contract and the context plugins run against.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use braid_proto::{Capability, Packet};
use crossfire::{MAsyncTx, mpmc};
use serde::Serialize;

use crate::config::Config;
use crate::device::RemoteDevice;
use crate::manager::ManagerEvent;
use crate::services::DesktopServices;

/// What a plugin tells the UI and the identity packet about itself.
#[derive(Debug, Clone, Copy)]
pub struct PluginMetadata {
    /// Stable id, also the config key.
    pub id: &'static str,
    /// Human readable name.
    pub name: &'static str,
    /// One-line description.
    pub description: &'static str,
    /// Packet types this plugin consumes.
    pub incoming: &'static [&'static str],
    /// Packet types this plugin produces.
    pub outgoing: &'static [&'static str],
    /// Whether the plugin starts enabled.
    pub default_enabled: bool,
}

impl PluginMetadata {
    /// The incoming capability names for our identity packet.
    pub fn incoming_capabilities(&self) -> Vec<String> {
        self.incoming.iter().map(|name| (*name).to_string()).collect()
    }

    /// The outgoing capability names for our identity packet.
    pub fn outgoing_capabilities(&self) -> Vec<String> {
        self.outgoing.iter().map(|name| (*name).to_string()).collect()
    }

    /// The capabilities this plugin advertises, filtered to the ones braid
    /// knows about so a typo cannot leak onto the wire.
    ///
    /// A capability named in both directions is reported once.
    pub fn known_capabilities(&self) -> Vec<Capability> {
        let mut seen = Vec::new();
        for name in self.incoming.iter().chain(self.outgoing.iter()) {
            if let Some(capability) = Capability::from_str_opt(name)
                && !seen.contains(&capability)
            {
                seen.push(capability);
            }
        }
        seen
    }
}

/// One protocol plugin.
#[async_trait]
pub trait Plugin: Send + Sync + std::fmt::Debug {
    /// Static description.
    fn metadata(&self) -> &'static PluginMetadata;

    /// Handle one packet addressed to this plugin.
    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()>;

    /// Called once a channel is established. Use it to send the plugin's
    /// opening requests.
    async fn on_connected(&self, _ctx: &PluginContext) -> Result<()> {
        Ok(())
    }

    /// Called when the channel closes so the plugin can release resources.
    async fn on_disconnected(&self, _ctx: &PluginContext) {}

    /// Called when the device is unpaired, so cached state can be dropped.
    async fn on_unpaired(&self, _ctx: &PluginContext) {}
}

/// Everything a plugin is allowed to reach.
#[derive(Debug, Clone)]
pub struct PluginContext {
    /// The device this session belongs to.
    pub device: Arc<RemoteDevice>,
    /// This installation's configuration.
    pub config: Arc<Config>,
    /// Desktop services.
    pub services: Arc<DesktopServices>,
    /// Manager events, for the daemon to translate to D-Bus.
    pub events: MAsyncTx<mpmc::Array<ManagerEvent>>,
}

impl PluginContext {
    /// Build a context.
    pub fn new(
        device: Arc<RemoteDevice>,
        config: Arc<Config>,
        services: Arc<DesktopServices>,
        events: MAsyncTx<mpmc::Array<ManagerEvent>>,
    ) -> Self {
        Self { device, config, services, events }
    }

    /// Send a packet whose body is a serialisable struct.
    pub async fn send<T: Serialize + Sync>(&self, packet_type: &str, body: &T) -> Result<()> {
        let packet = Packet::from_serializable(packet_type, body)
            .with_context(|| format!("building a {packet_type} packet"))?;
        self.device.send(packet).await
    }

    /// Send a pre-built packet.
    pub async fn send_packet(&self, packet: Packet) -> Result<()> {
        self.device.send(packet).await
    }

    /// Emit a manager event, ignoring the case where nobody is listening.
    pub async fn emit(&self, event: ManagerEvent) {
        if self.events.send(event).await.is_err() {
            tracing::trace!("no manager event listener");
        }
    }

    /// The peer's device id.
    pub async fn device_id(&self) -> String {
        self.device.id().await
    }

    /// The peer's name.
    pub async fn device_name(&self) -> String {
        self.device.name().await
    }

    /// The address of the live connection, which payload sockets live at.
    pub async fn peer_address(&self) -> Result<SocketAddr> {
        self.device.address().await.context("the device has no known address")
    }

    /// Whether the peer advertised a capability.
    pub async fn peer_supports(&self, packet_type: &str) -> bool {
        self.device.supports(packet_type).await
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::device::PacketSender;
    use crate::services::DesktopServices;
    use crate::transport::PeerCertificate;
    use braid_proto::{DeviceType, Identity};
    use crossfire::{AsyncRx, MAsyncRx, mpmc, mpsc};

    /// A context backed by an in-memory connection, plus the packet queue so a
    /// test can inspect what the plugin sent.
    pub(crate) async fn context(
        name: &str,
    ) -> (
        PluginContext,
        Arc<RemoteDevice>,
        AsyncRx<mpsc::Array<braid_proto::Packet>>,
        MAsyncRx<mpmc::Array<ManagerEvent>>,
    ) {
        let services = DesktopServices::null(
            std::env::temp_dir().join(format!("braid-plugin-downloads-{name}")),
        )
        .await
        .expect("in-memory desktop services");
        context_with_services(name, services).await
    }

    /// The same context with caller-supplied desktop services, so a test can
    /// install fake sinks, a call-media pauser or a live MPRIS service.
    pub(crate) async fn context_with_services(
        name: &str,
        services: DesktopServices,
    ) -> (
        PluginContext,
        Arc<RemoteDevice>,
        AsyncRx<mpsc::Array<braid_proto::Packet>>,
        MAsyncRx<mpmc::Array<ManagerEvent>>,
    ) {
        let config = Arc::new(Config {
            commands: crate::services::default_commands(),
            device: crate::config::DeviceConfig::generate(),
            config_dir: std::env::temp_dir().join(format!("braid-plugin-test-{name}")),
            listen_port: crate::config::DEFAULT_LISTEN_PORT,
            plugins: Default::default(),
            discoverable: true,
            telephony: crate::config::TelephonyConfig::default(),
            telephony_overrides: Default::default(),
            clipboard: crate::config::ClipboardConfig::default(),
        });
        let identity = Identity::new(
            "0123456789abcdef0123456789abcdef",
            "test-phone",
            DeviceType::new("phone"),
            Vec::new(),
            Vec::new(),
        );
        let device = RemoteDevice::new(identity, PeerCertificate::default()).shared();
        // Every real daemon loads a certificate before plugins run; payload
        // transfers (file shares, notification icons) depend on it.
        services.set_certificate(
            crate::trust::Certificate::generate("0123456789abcdef0123456789abcdef")
                .expect("generating a test certificate"),
        );
        let services = Arc::new(services);
        let (packets, packets_rx) = mpsc::bounded_async(16);
        device.set_sender(Some(PacketSender::new(packets))).await;
        device.set_state(crate::device::DeviceState::Connected).await;
        let (events, events_rx) = mpmc::bounded_async(16);
        let ctx = PluginContext::new(device.clone(), config, services, events);
        (ctx, device, packets_rx, events_rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> PluginMetadata {
        PluginMetadata {
            id: "test",
            name: "Test",
            description: "test plugin",
            incoming: &["kdeconnect.ping", "kdeconnect.nonsense"],
            outgoing: &["kdeconnect.ping"],
            default_enabled: true,
        }
    }

    #[test]
    fn capabilities_are_grouped_and_filtered() {
        let metadata = metadata();
        assert_eq!(
            metadata.incoming_capabilities(),
            vec!["kdeconnect.ping", "kdeconnect.nonsense"]
        );
        assert_eq!(metadata.outgoing_capabilities(), vec!["kdeconnect.ping"]);
        assert_eq!(metadata.known_capabilities(), vec![Capability::Ping]);
    }
}
