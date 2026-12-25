//! `kdeconnect.shareinputdevices` — hand the pointer between devices.
//!
//! When a pointer crosses a screen edge, the device that owned it sends
//! `kdeconnect.shareinputdevices.request` with the edge it left through and the
//! offset within it. The receiving device positions its own pointer at the
//! matching spot, and when the pointer later comes back it answers with
//! `kdeconnect.shareinputdevices` carrying `releaseDeltax`/`releaseDeltay` so
//! the original device can resume where it left off.
//!
//! Braid exposes both directions and leaves the edge detection to the desktop
//! layer: on Wayland a pointer cannot be observed globally without a remote
//! desktop session, so the plugin translates packets and lets a provider decide
//! when the pointer actually crosses.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{Packet, ShareInputDevices, ShareInputDevicesRequest};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

/// Where the pointer left, as the protocol's Qt edge flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    /// The top edge (`Qt::TopEdge`).
    Top,
    /// The left edge (`Qt::LeftEdge`).
    Left,
    /// The right edge (`Qt::RightEdge`).
    Right,
    /// The bottom edge (`Qt::BottomEdge`).
    Bottom,
}

impl Edge {
    /// The Qt flag for this edge.
    pub const fn flag(self) -> i64 {
        match self {
            Edge::Top => 0x0_0008,
            Edge::Left => 0x0_0004,
            Edge::Right => 0x0_0002,
            Edge::Bottom => 0x0_0001,
        }
    }

    /// Decode a Qt edge flag, or `None` when several or no bits are set.
    pub const fn from_flag(flag: i64) -> Option<Self> {
        match flag {
            0x0_0008 => Some(Edge::Top),
            0x0_0004 => Some(Edge::Left),
            0x0_0002 => Some(Edge::Right),
            0x0_0001 => Some(Edge::Bottom),
            _ => None,
        }
    }
}

/// Where a peer handed the pointer back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerRelease {
    /// Horizontal offset from the edge.
    pub delta_x: f64,
    /// Vertical offset from the edge.
    pub delta_y: f64,
}

static METADATA: PluginMetadata = PluginMetadata {
    id: "shareinputdevices",
    name: "Share input devices",
    description: "Move the pointer between the screens of two devices.",
    incoming: &["kdeconnect.shareinputdevices", "kdeconnect.shareinputdevices.request"],
    outgoing: &["kdeconnect.shareinputdevices", "kdeconnect.shareinputdevices.request"],
    default_enabled: true,
};

/// Pointer handover.
#[derive(Debug, Default, Clone)]
pub struct ShareInputPlugin {
    /// The last release each peer reported, keyed by device id.
    releases: Arc<Mutex<HashMap<String, PointerRelease>>>,
}

impl ShareInputPlugin {
    /// Ask a peer to take the pointer, entering through `edge`.
    pub async fn request(
        &self,
        ctx: &PluginContext,
        edge: Edge,
        delta_x: f64,
        delta_y: f64,
    ) -> Result<()> {
        let request = ShareInputDevicesRequest {
            exit_edge: Some(edge.flag()),
            delta_x: Some(delta_x),
            delta_y: Some(delta_y),
        };
        ctx.send("kdeconnect.shareinputdevices.request", &request).await
    }

    /// Hand the pointer back to a peer.
    pub async fn release(&self, ctx: &PluginContext, delta_x: f64, delta_y: f64) -> Result<()> {
        let release =
            ShareInputDevices { release_delta_x: Some(delta_x), release_delta_y: Some(delta_y) };
        ctx.send("kdeconnect.shareinputdevices", &release).await
    }

    /// The last release a peer reported, if it has handed the pointer back.
    pub async fn last_release(&self, device_id: &str) -> Option<PointerRelease> {
        self.releases.lock().await.get(device_id).copied()
    }
}

#[async_trait]
impl Plugin for ShareInputPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let device_id = ctx.device_id().await;
        if packet.is("kdeconnect.shareinputdevices.request") {
            let request: ShareInputDevicesRequest =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            ctx.emit(ManagerEvent::ShareInputRequested {
                device_id,
                exit_edge: request.exit_edge.unwrap_or(0),
                delta_x: request.delta_x.unwrap_or(0.0),
                delta_y: request.delta_y.unwrap_or(0.0),
            })
            .await;
            return Ok(());
        }

        let release: ShareInputDevices =
            serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let release = PointerRelease {
            delta_x: release.release_delta_x.unwrap_or(0.0),
            delta_y: release.release_delta_y.unwrap_or(0.0),
        };
        self.releases.lock().await.insert(device_id.clone(), release);
        ctx.emit(ManagerEvent::ShareInputReleased {
            device_id,
            delta_x: release.delta_x,
            delta_y: release.delta_y,
        })
        .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_carries_the_edge_and_offset() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("shareinput-request").await;
        ShareInputPlugin::default().request(&ctx, Edge::Right, 12.0, 34.5).await.unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.shareinputdevices.request");
        assert_eq!(packet.get_i64("exitEdge"), Some(Edge::Right.flag()));
        assert_eq!(packet.get("deltax"), Some(&serde_json::json!(12.0)));
        assert_eq!(packet.get("deltay"), Some(&serde_json::json!(34.5)));
    }

    #[tokio::test]
    async fn a_release_uses_the_protocol_spelling() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("shareinput-release").await;
        ShareInputPlugin::default().release(&ctx, 5.0, 6.0).await.unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.shareinputdevices");
        assert_eq!(packet.get("releaseDeltax"), Some(&serde_json::json!(5.0)));
        assert_eq!(packet.get("releaseDeltay"), Some(&serde_json::json!(6.0)));
    }

    #[tokio::test]
    async fn a_peer_release_is_remembered() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("shareinput-received").await;
        let plugin = ShareInputPlugin::default();
        let mut packet = Packet::new("kdeconnect.shareinputdevices");
        packet.set("releaseDeltax", serde_json::json!(3.0));
        packet.set("releaseDeltay", serde_json::json!(4.0));
        plugin.handle(&ctx, packet).await.unwrap();

        let release = plugin.last_release(&ctx.device_id().await).await.unwrap();
        assert_eq!(release.delta_x, 3.0);
        assert_eq!(release.delta_y, 4.0);
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::ShareInputReleased { .. }));
    }

    #[test]
    fn edges_round_trip_through_their_flags() {
        for edge in [Edge::Top, Edge::Left, Edge::Right, Edge::Bottom] {
            assert_eq!(Edge::from_flag(edge.flag()), Some(edge));
        }
        assert_eq!(Edge::from_flag(0), None);
        assert_eq!(Edge::from_flag(0x0_0003), None);
    }
}
