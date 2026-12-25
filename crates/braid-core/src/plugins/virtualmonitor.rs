//! `kdeconnect.virtualmonitor` — a phone as an extra display.
//!
//! The phone announces what it can display: a list of resolutions and whether
//! it can act as an RDP client or host a virtual monitor itself. The desktop
//! then answers with `kdeconnect.virtualmonitor.request` carrying the protocol,
//! credentials and port of a stream it has started, and the phone connects to
//! it as a client.
//!
//! Braid does not create the stream itself: a virtual output needs compositor
//! support that no portable API offers. It keeps the phone's capabilities and
//! forwards the connection details the desktop hands it, so the shell or a
//! companion app can own the streaming half.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{Packet, VirtualMonitor, VirtualMonitorRequest};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "virtualmonitor",
    name: "Virtual monitor",
    description: "Use a phone as an extra display.",
    incoming: &["kdeconnect.virtualmonitor"],
    outgoing: &["kdeconnect.virtualmonitor.request"],
    default_enabled: true,
};

/// One resolution a peer can display.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolution {
    /// `WIDTHxHEIGHT`, as the peer spells it.
    pub resolution: String,
    /// Display scale factor.
    pub scale: f64,
}

/// What a peer said it can display.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Capabilities {
    /// Resolutions the peer offers.
    pub resolutions: Vec<Resolution>,
    /// Whether the peer can act as an RDP client.
    pub supports_rdp: bool,
    /// Whether the peer can host a virtual monitor itself.
    pub supports_virt_mon: bool,
    /// Why the peer could not start a monitor, when it said so.
    pub failed: Option<String>,
}

impl Capabilities {
    fn from_body(body: &VirtualMonitor) -> Self {
        Self {
            resolutions: body
                .resolutions
                .as_deref()
                .unwrap_or_default()
                .iter()
                .filter_map(|entry| {
                    Some(Resolution {
                        resolution: entry.resolution.clone()?,
                        scale: entry.scale.unwrap_or(1.0),
                    })
                })
                .collect(),
            supports_rdp: body.supports_rdp.unwrap_or(false),
            supports_virt_mon: body.supports_virt_mon.unwrap_or(false),
            failed: body.failed.clone(),
        }
    }
}

/// Virtual monitor capabilities, keyed by device id.
#[derive(Debug, Default, Clone)]
pub struct VirtualMonitorPlugin {
    /// What each peer last announced.
    peers: Arc<Mutex<HashMap<String, Capabilities>>>,
}

impl VirtualMonitorPlugin {
    /// What a peer last announced, if it has said anything yet.
    pub async fn capabilities(&self, device_id: &str) -> Option<Capabilities> {
        self.peers.lock().await.get(device_id).cloned()
    }

    /// Tell a peer where to connect to the stream the desktop started.
    pub async fn request(
        &self,
        ctx: &PluginContext,
        protocol: &str,
        username: &str,
        password: &str,
        port: u16,
    ) -> Result<()> {
        let body = VirtualMonitorRequest {
            protocol: Some(protocol.to_owned()),
            username: Some(username.to_owned()),
            password: Some(password.to_owned()),
            port: Some(port),
        };
        ctx.send("kdeconnect.virtualmonitor.request", &body).await
    }
}

#[async_trait]
impl Plugin for VirtualMonitorPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let body: VirtualMonitor = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let capabilities = Capabilities::from_body(&body);
        let device_id = ctx.device_id().await;
        self.peers.lock().await.insert(device_id.clone(), capabilities.clone());
        ctx.emit(ManagerEvent::VirtualMonitor {
            device_id,
            resolutions: capabilities
                .resolutions
                .iter()
                .map(|entry| (entry.resolution.clone(), entry.scale))
                .collect(),
            supports_rdp: capabilities.supports_rdp,
            supports_virt_mon: capabilities.supports_virt_mon,
            failed: capabilities.failed,
        })
        .await;
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.peers.lock().await.remove(&device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_announcement_is_remembered_and_published() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("virtualmonitor-announce").await;
        let plugin = VirtualMonitorPlugin::default();
        let mut packet = Packet::new("kdeconnect.virtualmonitor");
        packet.set(
            "resolutions",
            serde_json::json!([
                {"resolution": "1920x1080", "scale": 1.0},
                {"resolution": "2560x1600", "scale": 1.5},
            ]),
        );
        packet.set("supports_rdp", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();

        let capabilities = plugin.capabilities(&ctx.device_id().await).await.unwrap();
        assert_eq!(capabilities.resolutions.len(), 2);
        assert_eq!(capabilities.resolutions[1].scale, 1.5);
        assert!(capabilities.supports_rdp);
        assert!(!capabilities.supports_virt_mon);

        let event = events.recv().await.unwrap();
        assert!(matches!(
            event,
            ManagerEvent::VirtualMonitor { supports_rdp: true, ref resolutions, .. }
                if resolutions.len() == 2
        ));
    }

    #[tokio::test]
    async fn a_failure_is_carried_through() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("virtualmonitor-failed").await;
        let plugin = VirtualMonitorPlugin::default();
        let mut packet = Packet::new("kdeconnect.virtualmonitor");
        packet.set("failed", serde_json::json!("no encoder"));
        plugin.handle(&ctx, packet).await.unwrap();

        assert_eq!(
            plugin.capabilities(&ctx.device_id().await).await.unwrap().failed.as_deref(),
            Some("no encoder")
        );
        assert!(matches!(
            events.recv().await.unwrap(),
            ManagerEvent::VirtualMonitor { failed: Some(ref reason), .. } if reason == "no encoder"
        ));
    }

    #[tokio::test]
    async fn a_request_carries_the_connection_details() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("virtualmonitor-request").await;
        VirtualMonitorPlugin::default()
            .request(&ctx, "rdp", "braid", "secret", 3389u16)
            .await
            .unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.virtualmonitor.request");
        assert_eq!(packet.get("protocol"), Some(&serde_json::json!("rdp")));
        assert_eq!(packet.get("username"), Some(&serde_json::json!("braid")));
        assert_eq!(packet.get("password"), Some(&serde_json::json!("secret")));
        assert_eq!(packet.get("port"), Some(&serde_json::json!(3389)));
    }

    #[tokio::test]
    async fn disconnecting_forgets_the_capabilities() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("virtualmonitor-disconnect").await;
        let plugin = VirtualMonitorPlugin::default();
        plugin.handle(&ctx, Packet::new("kdeconnect.virtualmonitor")).await.unwrap();
        plugin.on_disconnected(&ctx).await;

        assert_eq!(plugin.capabilities(&ctx.device_id().await).await, None);
    }
}
