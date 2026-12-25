//! `kdeconnect.battery` — exchange charge levels.

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{BatteryRequest, BatteryStatus, Packet};

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "battery",
    name: "Battery",
    description: "Show the phone's battery level on the desktop and vice versa.",
    incoming: &["kdeconnect.battery", "kdeconnect.battery.request"],
    outgoing: &["kdeconnect.battery", "kdeconnect.battery.request"],
    default_enabled: true,
};

/// Battery status both ways.
#[derive(Debug, Default, Clone, Copy)]
pub struct BatteryPlugin;

impl BatteryPlugin {
    /// Ask the peer to report its battery now.
    pub async fn request(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.battery.request", &BatteryRequest::default()).await
    }
}

#[async_trait]
impl Plugin for BatteryPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        self.request(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.battery.request") {
            let state = ctx.services.battery.battery().await?;
            ctx.send("kdeconnect.battery", &BatteryStatus::new(state.charge, state.charging))
                .await?;
            return Ok(());
        }

        let status: BatteryStatus = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        ctx.emit(ManagerEvent::Battery {
            device_id: ctx.device_id().await,
            charge: status.current_charge,
            charging: status.is_charging,
            threshold: status.threshold_event,
        })
        .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn requests_the_peer_battery_on_connect() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("battery").await;
        BatteryPlugin.on_connected(&ctx).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.battery.request");
        assert_eq!(packet.get_bool("request"), Some(true));
    }

    #[tokio::test]
    async fn reports_status_to_the_manager() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("battery-status").await;
        let mut packet = Packet::new("kdeconnect.battery");
        packet.set("currentCharge", serde_json::json!(55));
        packet.set("isCharging", serde_json::json!(true));

        BatteryPlugin.handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Battery { charge, charging, .. } => {
                assert_eq!(charge, 55);
                assert!(charging);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_threshold_crossing_reaches_the_desktop() {
        // The Shell extension raises its battery warning from this field; a
        // dropped threshold would silently disable the notification.
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("battery-threshold").await;
        let mut packet = Packet::new("kdeconnect.battery");
        packet.set("currentCharge", serde_json::json!(9));
        packet.set("isCharging", serde_json::json!(false));
        packet.set("thresholdEvent", serde_json::json!(1));

        BatteryPlugin.handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Battery { charge, threshold, .. } => {
                assert_eq!(charge, 9);
                assert_eq!(threshold, 1, "the low-battery crossing is preserved");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn answers_a_battery_request() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("battery-request").await;
        BatteryPlugin.handle(&ctx, Packet::new("kdeconnect.battery.request")).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.battery");
        assert_eq!(packet.get_i64("currentCharge"), Some(100));
    }
}
