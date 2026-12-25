//! `kdeconnect.ping` — the "find my phone" button's little sibling.

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{Packet, Ping};

use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "ping",
    name: "Ping",
    description: "Send a notification to the other device.",
    incoming: &["kdeconnect.ping"],
    outgoing: &["kdeconnect.ping"],
    default_enabled: true,
};

/// Sends and shows pings.
#[derive(Debug, Default, Clone, Copy)]
pub struct PingPlugin;

impl PingPlugin {
    /// Send a ping, optionally with a message.
    pub async fn send(&self, ctx: &PluginContext, message: Option<String>) -> Result<()> {
        ctx.send("kdeconnect.ping", &Ping { message }).await
    }
}

#[async_trait]
impl Plugin for PingPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let ping: Ping = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let message = ping.message.unwrap_or_default();
        let body = if message.is_empty() {
            format!("Ping from {}", ctx.device_name().await)
        } else {
            message
        };
        ctx.services.notify("Braid", "Ping", &body, &[], false).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sends_and_receives_pings() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("ping").await;
        PingPlugin.send(&ctx, Some("hello".into())).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.ping");
        assert_eq!(packet.get_str("message"), Some("hello"));

        let empty = PingPlugin.send(&ctx, None).await;
        assert!(empty.is_ok());
    }

    #[tokio::test]
    async fn ignores_a_bad_body() {
        let (ctx, _device, _packets, _events) = crate::plugin::testing::context("ping-bad").await;
        let mut packet = Packet::new("kdeconnect.ping");
        packet.set("message", serde_json::json!(42));
        assert!(PingPlugin.handle(&ctx, packet).await.is_err());
    }
}
