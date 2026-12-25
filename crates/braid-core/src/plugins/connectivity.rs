//! `kdeconnect.connectivity_report` — the phone's cellular signal.

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{ConnectivityReport, ConnectivityReportRequest, Packet};

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "connectivity_report",
    name: "Connectivity report",
    description: "Show the phone's mobile network and signal strength.",
    incoming: &["kdeconnect.connectivity_report", "kdeconnect.connectivity_report.request"],
    outgoing: &["kdeconnect.connectivity_report", "kdeconnect.connectivity_report.request"],
    default_enabled: true,
};

/// Signal strength reporting.
#[derive(Debug, Default, Clone, Copy)]
pub struct ConnectivityPlugin;

impl ConnectivityPlugin {
    /// Ask the peer for its cellular status now.
    pub async fn request(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.connectivity_report.request", &ConnectivityReportRequest::default())
            .await
    }
}

#[async_trait]
impl Plugin for ConnectivityPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        self.request(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let report: ConnectivityReport =
            serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let Some(primary) = report.primary() else {
            return Ok(());
        };
        ctx.emit(ManagerEvent::Connectivity {
            device_id: ctx.device_id().await,
            name: primary.name.clone().unwrap_or_default(),
            network_type: primary.network_type.clone().unwrap_or_default(),
            signal_strength: primary.signal_strength.unwrap_or(0),
        })
        .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn emits_the_primary_subscription() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("connectivity").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.connectivity_report","body":{
                "signalStrengths":{
                  "1":{"name":"Backup","networkType":"5G","signalStrength":90},
                  "0":{"name":"Primary","networkType":"LTE","signalStrength":45}
                }}}"#,
        )
        .unwrap();

        ConnectivityPlugin.handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Connectivity { name, network_type, signal_strength, .. } => {
                assert_eq!(name, "Primary");
                assert_eq!(network_type, "LTE");
                assert_eq!(signal_strength, 45);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn empty_reports_are_ignored() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("connectivity-empty").await;
        ConnectivityPlugin
            .handle(&ctx, Packet::new("kdeconnect.connectivity_report"))
            .await
            .unwrap();
        assert!(events.try_recv().is_err());
    }
}
