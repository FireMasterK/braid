//! `kdeconnect.digitizer.session` and `kdeconnect.digitizer` — a phone as a
//! drawing tablet.
//!
//! The phone opens a session with the size of its drawing surface, then streams
//! stylus positions and pressure. Braid turns that into a virtual `uinput`
//! tablet so any application sees a normal pen device, and mirrors the same
//! events on D-Bus for desktops that would rather draw themselves.
//!
//! Only one session is live at a time: a virtual tablet is a single device, and
//! two phones drawing at once would fight over the same pointer.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use braid_desktop::{TabletEvent, TabletSession, TabletTool};
use braid_proto::{DigitizerEvent, DigitizerSession, Packet};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "digitizer",
    name: "Digitizer",
    description: "Use a phone as a drawing tablet.",
    incoming: &["kdeconnect.digitizer.session", "kdeconnect.digitizer"],
    outgoing: &["kdeconnect.digitizer.session", "kdeconnect.digitizer"],
    default_enabled: true,
};

/// The surface a peer is drawing on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Surface {
    /// Width in the peer's units.
    pub width: i64,
    /// Height in the peer's units.
    pub height: i64,
    /// Horizontal resolution in pixels per millimetre.
    pub resolution_x: i64,
    /// Vertical resolution in pixels per millimetre.
    pub resolution_y: i64,
}

impl Surface {
    fn from_body(body: &DigitizerSession) -> Self {
        Self {
            width: body.width.unwrap_or(0),
            height: body.height.unwrap_or(0),
            resolution_x: body.resolution_x.unwrap_or(0),
            resolution_y: body.resolution_y.unwrap_or(0),
        }
    }

    fn tablet(self) -> TabletSession {
        TabletSession { width: self.width, height: self.height }
    }
}

/// Drawing tablet sessions, keyed by device id.
#[derive(Debug, Default, Clone)]
pub struct DigitizerPlugin {
    /// The surface each peer opened, if it has one open.
    sessions: Arc<Mutex<HashMap<String, Surface>>>,
}

impl DigitizerPlugin {
    /// The surface a peer is drawing on, if it has an open session.
    pub async fn surface(&self, device_id: &str) -> Option<Surface> {
        self.sessions.lock().await.get(device_id).copied()
    }

    /// Ask a peer to start drawing on a surface of the given size.
    pub async fn start_session(&self, ctx: &PluginContext, surface: Surface) -> Result<()> {
        let body = DigitizerSession {
            action: Some("start".to_owned()),
            width: Some(surface.width),
            height: Some(surface.height),
            resolution_x: Some(surface.resolution_x),
            resolution_y: Some(surface.resolution_y),
        };
        ctx.send("kdeconnect.digitizer.session", &body).await
    }

    /// Ask a peer to stop drawing.
    pub async fn end_session(&self, ctx: &PluginContext) -> Result<()> {
        let body =
            DigitizerSession { action: Some("end".to_owned()), ..DigitizerSession::default() };
        ctx.send("kdeconnect.digitizer.session", &body).await
    }

    /// Send one stylus event to a peer.
    pub async fn send_event(&self, ctx: &PluginContext, event: DigitizerEvent) -> Result<()> {
        ctx.send("kdeconnect.digitizer", &event).await
    }

    /// Open the local tablet for a peer's session.
    async fn open(&self, ctx: &PluginContext, surface: Surface) {
        let device_id = ctx.device_id().await;
        if let Err(error) = ctx.services.tablet.start(surface.tablet()) {
            tracing::warn!(%error, "opening the virtual tablet failed");
        }
        self.sessions.lock().await.insert(device_id.clone(), surface);
        ctx.emit(ManagerEvent::DigitizerSession {
            device_id,
            active: true,
            width: surface.width,
            height: surface.height,
        })
        .await;
    }

    /// Close the local tablet for a peer's session.
    async fn close(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        let Some(surface) = self.sessions.lock().await.remove(&device_id) else {
            return;
        };
        if let Err(error) = ctx.services.tablet.end() {
            tracing::warn!(%error, "closing the virtual tablet failed");
        }
        ctx.emit(ManagerEvent::DigitizerSession {
            device_id,
            active: false,
            width: surface.width,
            height: surface.height,
        })
        .await;
    }
}

/// The tool a peer named, defaulting to the pen tip.
fn tool(name: Option<&str>) -> TabletTool {
    match name {
        Some("Rubber") => TabletTool::Rubber,
        _ => TabletTool::Pen,
    }
}

#[async_trait]
impl Plugin for DigitizerPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.digitizer.session") {
            let body: DigitizerSession =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            if body.is_start() {
                self.open(ctx, Surface::from_body(&body)).await;
            } else if body.is_end() {
                self.close(ctx).await;
            } else {
                tracing::debug!(action = ?body.action, "the digitizer ignored an unknown action");
            }
            return Ok(());
        }

        let body: DigitizerEvent = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        let device_id = ctx.device_id().await;
        let event = TabletEvent {
            active: body.active.unwrap_or(false),
            touching: body.touching.unwrap_or(false),
            tool: tool(body.tool.as_deref()),
            x: body.x.unwrap_or(0.0),
            y: body.y.unwrap_or(0.0),
            pressure: body.pressure.unwrap_or(0.0),
        };
        if let Err(error) = ctx.services.tablet.event(event) {
            tracing::debug!(%error, "injecting a tablet event failed");
        }
        ctx.emit(ManagerEvent::DigitizerEvent {
            device_id,
            active: event.active,
            touching: event.touching,
            tool: match event.tool {
                TabletTool::Pen => "Pen".to_owned(),
                TabletTool::Rubber => "Rubber".to_owned(),
            },
            x: event.x,
            y: event.y,
            pressure: event.pressure,
        })
        .await;
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        self.close(ctx).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use braid_desktop::TabletInjector;
    use std::sync::Mutex as StdMutex;

    /// A tablet that records what it was asked to do.
    #[derive(Debug, Default)]
    struct RecordingTablet {
        started: StdMutex<Option<TabletSession>>,
        events: StdMutex<Vec<TabletEvent>>,
        ended: StdMutex<bool>,
    }

    impl TabletInjector for RecordingTablet {
        fn start(&self, session: TabletSession) -> Result<()> {
            *self.started.lock().unwrap() = Some(session);
            Ok(())
        }

        fn end(&self) -> Result<()> {
            *self.ended.lock().unwrap() = true;
            Ok(())
        }

        fn event(&self, event: TabletEvent) -> Result<()> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_start_opens_the_tablet_with_the_peer_surface() {
        let tablet = Arc::new(RecordingTablet::default());
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_tablet(tablet.clone());
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context_with_services("digitizer-start", services).await;

        let plugin = DigitizerPlugin::default();
        let mut packet = Packet::new("kdeconnect.digitizer.session");
        packet.set("action", serde_json::json!("start"));
        packet.set("width", serde_json::json!(1080));
        packet.set("height", serde_json::json!(1920));
        plugin.handle(&ctx, packet).await.unwrap();

        assert_eq!(
            *tablet.started.lock().unwrap(),
            Some(TabletSession { width: 1080, height: 1920 })
        );
        assert_eq!(
            plugin.surface(&ctx.device_id().await).await,
            Some(Surface { width: 1080, height: 1920, resolution_x: 0, resolution_y: 0 })
        );
        assert!(matches!(
            events.recv().await.unwrap(),
            ManagerEvent::DigitizerSession { active: true, width: 1080, height: 1920, .. }
        ));
    }

    #[tokio::test]
    async fn an_end_closes_the_tablet() {
        let tablet = Arc::new(RecordingTablet::default());
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_tablet(tablet.clone());
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context_with_services("digitizer-end", services).await;

        let plugin = DigitizerPlugin::default();
        let mut start = Packet::new("kdeconnect.digitizer.session");
        start.set("action", serde_json::json!("start"));
        start.set("width", serde_json::json!(100));
        start.set("height", serde_json::json!(100));
        plugin.handle(&ctx, start).await.unwrap();
        let _ = events.recv().await.unwrap();

        let mut end = Packet::new("kdeconnect.digitizer.session");
        end.set("action", serde_json::json!("end"));
        plugin.handle(&ctx, end).await.unwrap();

        assert!(*tablet.ended.lock().unwrap());
        assert_eq!(plugin.surface(&ctx.device_id().await).await, None);
        assert!(matches!(
            events.recv().await.unwrap(),
            ManagerEvent::DigitizerSession { active: false, .. }
        ));
    }

    #[tokio::test]
    async fn a_pen_event_reaches_the_tablet_and_the_bus() {
        let tablet = Arc::new(RecordingTablet::default());
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_tablet(tablet.clone());
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context_with_services("digitizer-event", services).await;

        let plugin = DigitizerPlugin::default();
        let mut packet = Packet::new("kdeconnect.digitizer");
        packet.set("active", serde_json::json!(true));
        packet.set("touching", serde_json::json!(true));
        packet.set("tool", serde_json::json!("Rubber"));
        packet.set("x", serde_json::json!(12.5));
        packet.set("y", serde_json::json!(34.0));
        packet.set("pressure", serde_json::json!(0.75));
        plugin.handle(&ctx, packet).await.unwrap();

        let injected = tablet.events.lock().unwrap()[0];
        assert_eq!(injected.tool, TabletTool::Rubber);
        assert_eq!(injected.x, 12.5);
        assert_eq!(injected.pressure, 0.75);

        let event = events.recv().await.unwrap();
        assert!(matches!(
            event,
            ManagerEvent::DigitizerEvent { touching: true, tool: ref name, .. } if name == "Rubber"
        ));
    }

    #[tokio::test]
    async fn a_start_packet_uses_the_protocol_spelling() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("digitizer-send").await;
        DigitizerPlugin::default()
            .start_session(
                &ctx,
                Surface { width: 800, height: 600, resolution_x: 4, resolution_y: 4 },
            )
            .await
            .unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.digitizer.session");
        assert_eq!(packet.get("action"), Some(&serde_json::json!("start")));
        assert_eq!(packet.get("resolutionX"), Some(&serde_json::json!(4)));
    }

    #[test]
    fn an_unknown_tool_falls_back_to_the_pen() {
        assert_eq!(tool(Some("Pen")), TabletTool::Pen);
        assert_eq!(tool(Some("Rubber")), TabletTool::Rubber);
        assert_eq!(tool(Some("Finger")), TabletTool::Pen);
        assert_eq!(tool(None), TabletTool::Pen);
    }
}
