//! `kdeconnect.mousepad` and `kdeconnect.presenter` — remote input.
//!
//! Both map the phone's input onto [`InputEvent`]s, which the desktop layer
//! injects through Mutter or `ydotool`. The presenters' `dx`/`dy` are screen
//! fractions, so they are scaled by 1000 to become pointer pixels.

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{InputEvent, Modifiers, Packet, PointerButton, keysym_for_special_key};
use serde_json::Value;

use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static MOUSEPAD_METADATA: PluginMetadata = PluginMetadata {
    id: "mousepad",
    name: "Remote input",
    description: "Use the phone as a touchpad and keyboard.",
    incoming: &["kdeconnect.mousepad.request", "kdeconnect.mousepad.keyboardstate"],
    outgoing: &["kdeconnect.mousepad.echo", "kdeconnect.mousepad.keyboardstate"],
    default_enabled: true,
};

static PRESENTER_METADATA: PluginMetadata = PluginMetadata {
    id: "presenter",
    name: "Presenter",
    description: "Use the phone as a presentation remote.",
    incoming: &["kdeconnect.presenter"],
    outgoing: &["kdeconnect.presenter"],
    default_enabled: true,
};

/// The phone-as-touchpad plugin.
#[derive(Debug, Default, Clone, Copy)]
pub struct MousepadPlugin;

/// The phone-as-remote plugin.
///
/// A presentation is useless if the screen blanks between slides, so an active
/// presenter holds a screen saver inhibition. The peer ends it with
/// `{"stop": true}`, or a disconnect does.
#[derive(Debug, Default)]
pub struct PresenterPlugin {
    /// The cookie of the current inhibition, keyed by device id.
    inhibitions: tokio::sync::Mutex<std::collections::HashMap<String, u32>>,
}

impl PresenterPlugin {
    /// Hold a screen saver inhibition for a device, once.
    async fn inhibit(&self, ctx: &PluginContext, device_id: &str) {
        if self.inhibitions.lock().await.contains_key(device_id) {
            return;
        }
        match ctx.services.screensaver.inhibit("braid presentation").await {
            Ok(Some(cookie)) => {
                self.inhibitions.lock().await.insert(device_id.to_owned(), cookie);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::debug!(%error, "the screen saver refused to be inhibited");
            }
        }
    }

    /// Release a device's inhibition, if it holds one.
    async fn release(&self, ctx: &PluginContext, device_id: &str) {
        let Some(cookie) = self.inhibitions.lock().await.remove(device_id) else {
            return;
        };
        if let Err(error) = ctx.services.screensaver.uninhibit(cookie).await {
            tracing::debug!(%error, "releasing the screen saver inhibition failed");
        }
    }
}

fn number(packet: &Packet, key: &str) -> Option<f64> {
    match packet.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn modifiers(packet: &Packet) -> Modifiers {
    Modifiers {
        alt: packet.get_bool("alt").unwrap_or(false),
        ctrl: packet.get_bool("ctrl").unwrap_or(false),
        shift: packet.get_bool("shift").unwrap_or(false),
        super_key: packet.get_bool("super").unwrap_or(false),
    }
}

async fn click(ctx: &PluginContext, button: PointerButton) -> Result<()> {
    ctx.services.input.dispatch(InputEvent::Button { button, pressed: true }).await?;
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    ctx.services.input.dispatch(InputEvent::Button { button, pressed: false }).await
}

async fn key(ctx: &PluginContext, packet: &Packet) -> Result<()> {
    let modifiers = modifiers(packet);
    if let Some(text) = packet.get_str("key") {
        if text.is_empty() || text == "\u{0}" {
            return Ok(());
        }
        return ctx
            .services
            .input
            .dispatch(InputEvent::Character { character: text.to_string(), modifiers })
            .await;
    }

    if let Some(code) = packet.get_i64("specialKey")
        && let Some(keysym) = keysym_for_special_key(code)
    {
        ctx.services.input.dispatch(InputEvent::Key { keysym, pressed: true, modifiers }).await?;
        ctx.services.input.dispatch(InputEvent::Key { keysym, pressed: false, modifiers }).await?;
    }
    Ok(())
}

async fn mousepad_input(ctx: &PluginContext, packet: &Packet) -> Result<()> {
    let input = ctx.services.input.as_ref();

    if packet.has("scroll") {
        return input
            .dispatch(InputEvent::Scroll {
                dx: number(packet, "dx").unwrap_or(0.0),
                dy: number(packet, "dy").unwrap_or(0.0),
            })
            .await;
    }

    if packet.has("dx") && packet.has("dy") {
        return input
            .dispatch(InputEvent::PointerMotion {
                dx: number(packet, "dx").unwrap_or(0.0),
                dy: number(packet, "dy").unwrap_or(0.0),
            })
            .await;
    }

    if packet.has("key") || packet.has("specialKey") {
        return key(ctx, packet).await;
    }

    if packet.has("singleclick") {
        return click(ctx, PointerButton::Left).await;
    }
    if packet.has("doubleclick") {
        click(ctx, PointerButton::Left).await?;
        return click(ctx, PointerButton::Left).await;
    }
    if packet.has("middleclick") {
        return click(ctx, PointerButton::Middle).await;
    }
    if packet.has("rightclick") {
        return click(ctx, PointerButton::Right).await;
    }
    if packet.has("singlehold") {
        return input
            .dispatch(InputEvent::Button { button: PointerButton::Left, pressed: true })
            .await;
    }
    if packet.has("singlerelease") {
        return input
            .dispatch(InputEvent::Button { button: PointerButton::Left, pressed: false })
            .await;
    }
    if packet.has("doublehold") || packet.has("leftbutton") {
        return input
            .dispatch(InputEvent::Button {
                button: PointerButton::Left,
                pressed: packet
                    .get_bool("leftbutton")
                    .or_else(|| packet.get_bool("doublehold"))
                    .unwrap_or(true),
            })
            .await;
    }
    if packet.has("rightbutton") {
        return input
            .dispatch(InputEvent::Button {
                button: PointerButton::Right,
                pressed: packet.get_bool("rightbutton").unwrap_or(true),
            })
            .await;
    }
    Ok(())
}

#[async_trait]
impl Plugin for MousepadPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &MOUSEPAD_METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.mousepad.keyboardstate") {
            let open = packet.get_bool("state").unwrap_or(false);
            ctx.services.input.dispatch(InputEvent::KeyboardState { open }).await?;
            return Ok(());
        }
        // An echo is the peer's acknowledgement of something we sent, not input.
        if packet.is("kdeconnect.mousepad.echo") {
            return Ok(());
        }

        let acknowledgement = packet.get_bool("sendAck").filter(|ack| *ack).map(|_| {
            let mut body = packet.body.clone();
            body.remove("sendAck");
            body.insert("isAck".to_owned(), Value::Bool(true));
            body
        });

        mousepad_input(ctx, &packet).await?;

        // The phone asks for an echo when it wants to know the event landed,
        // so it can show the character in its own text field without guessing.
        if let Some(body) = acknowledgement {
            ctx.send_packet(Packet::with_body("kdeconnect.mousepad.echo", body)).await?;
        }
        Ok(())
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.mousepad.keyboardstate", &serde_json::json!({"state": true})).await
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let _ = ctx.services.input.release_all().await;
    }
}

#[async_trait]
impl Plugin for PresenterPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &PRESENTER_METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let device_id = ctx.device_id().await;

        if packet.get_bool("stop").unwrap_or(false) {
            self.release(ctx, &device_id).await;
            return Ok(());
        }

        if packet.has("dx") || packet.has("dy") {
            let dx = number(&packet, "dx").unwrap_or(0.0) * 1000.0;
            let dy = number(&packet, "dy").unwrap_or(0.0) * 1000.0;
            if dx != 0.0 || dy != 0.0 {
                ctx.services.input.dispatch(InputEvent::PointerMotion { dx, dy }).await?;
            }
        }

        // Any pointer traffic means the peer is presenting; a stop packet is
        // what ends it.
        self.inhibit(ctx, &device_id).await;
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.release(ctx, &device_id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn keyboard_state_is_tracked() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("mousepad-state").await;
        let mut packet = Packet::new("kdeconnect.mousepad.keyboardstate");
        packet.set("state", serde_json::json!(false));
        MousepadPlugin.handle(&ctx, packet).await.unwrap();
    }

    #[tokio::test]
    async fn pointer_motion_reaches_the_input_backend() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("mousepad-motion").await;
        let mut packet = Packet::new("kdeconnect.mousepad.request");
        packet.set("dx", serde_json::json!(12.5));
        packet.set("dy", serde_json::json!(-3.0));
        MousepadPlugin.handle(&ctx, packet).await.unwrap();
    }

    #[tokio::test]
    async fn clicks_and_keys_do_not_error() {
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context("mousepad-clicks").await;
        for body in [
            serde_json::json!({"singleclick": true}),
            serde_json::json!({"doubleclick": true}),
            serde_json::json!({"middleclick": true}),
            serde_json::json!({"rightclick": true}),
            serde_json::json!({"singlehold": true}),
            serde_json::json!({"singlerelease": true}),
            serde_json::json!({"key": "a", "ctrl": true}),
            serde_json::json!({"specialKey": 12}),
            serde_json::json!({"specialKey": 999}),
            serde_json::json!({"scroll": true, "dx": 0, "dy": -1}),
        ] {
            let packet =
                Packet::with_body("kdeconnect.mousepad.request", body.as_object().unwrap().clone());
            MousepadPlugin.handle(&ctx, packet).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_request_asking_for_an_ack_is_echoed() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("mousepad-ack").await;
        let mut packet = Packet::new("kdeconnect.mousepad.request");
        packet.set("key", serde_json::json!("a"));
        packet.set("sendAck", serde_json::json!(true));
        MousepadPlugin.handle(&ctx, packet).await.unwrap();

        let echo = packets.recv().await.unwrap();
        assert_eq!(echo.packet_type, "kdeconnect.mousepad.echo");
        assert_eq!(echo.get("key"), Some(&serde_json::json!("a")));
        assert_eq!(echo.get("isAck"), Some(&serde_json::json!(true)));
        assert_eq!(echo.get("sendAck"), None, "the request flag is not echoed back");
    }

    #[tokio::test]
    async fn a_request_without_send_ack_is_not_echoed() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("mousepad-no-ack").await;
        let mut packet = Packet::new("kdeconnect.mousepad.request");
        packet.set("key", serde_json::json!("b"));
        MousepadPlugin.handle(&ctx, packet).await.unwrap();

        assert!(packets.try_recv().is_err(), "nothing should be sent back");
    }

    #[tokio::test]
    async fn presenter_motion_is_scaled() {
        let (ctx, _device, _packets, _events) = crate::plugin::testing::context("presenter").await;
        let mut packet = Packet::new("kdeconnect.presenter");
        packet.set("dx", serde_json::json!(0.01));
        packet.set("dy", serde_json::json!(0.0));
        PresenterPlugin::default().handle(&ctx, packet).await.unwrap();
    }

    /// A screen saver that remembers what it was asked to do.
    #[derive(Debug, Default)]
    struct FakeScreensaver {
        held: std::sync::Mutex<Vec<u32>>,
        released: std::sync::Mutex<Vec<u32>>,
    }

    #[async_trait::async_trait]
    impl braid_desktop::ScreensaverInhibitor for FakeScreensaver {
        async fn inhibit(&self, _reason: &str) -> Result<Option<u32>> {
            let mut held = self.held.lock().unwrap();
            let cookie = held.len() as u32 + 1;
            held.push(cookie);
            Ok(Some(cookie))
        }

        async fn uninhibit(&self, cookie: u32) -> Result<()> {
            self.released.lock().unwrap().push(cookie);
            Ok(())
        }
    }

    #[tokio::test]
    async fn presenting_inhibits_the_screen_saver_until_stop() {
        let screensaver = std::sync::Arc::new(FakeScreensaver::default());
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_screensaver(screensaver.clone());
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context_with_services("presenter-inhibit", services).await;

        let plugin = PresenterPlugin::default();
        for _ in 0..3 {
            let mut motion = Packet::new("kdeconnect.presenter");
            motion.set("dx", serde_json::json!(0.01));
            motion.set("dy", serde_json::json!(0.0));
            plugin.handle(&ctx, motion).await.unwrap();
        }
        assert_eq!(*screensaver.held.lock().unwrap(), vec![1], "one inhibition per session");

        let mut stop = Packet::new("kdeconnect.presenter");
        stop.set("stop", serde_json::json!(true));
        plugin.handle(&ctx, stop).await.unwrap();
        assert_eq!(*screensaver.released.lock().unwrap(), vec![1]);

        // A late motion starts a new session with a fresh cookie.
        let mut again = Packet::new("kdeconnect.presenter");
        again.set("dx", serde_json::json!(0.0));
        again.set("dy", serde_json::json!(0.02));
        plugin.handle(&ctx, again).await.unwrap();
        assert_eq!(*screensaver.held.lock().unwrap(), vec![1, 2]);
    }

    #[tokio::test]
    async fn disconnecting_releases_the_inhibition() {
        let screensaver = std::sync::Arc::new(FakeScreensaver::default());
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_screensaver(screensaver.clone());
        let (ctx, _device, _packets, _events) =
            crate::plugin::testing::context_with_services("presenter-disconnect", services).await;

        let plugin = PresenterPlugin::default();
        let mut motion = Packet::new("kdeconnect.presenter");
        motion.set("dx", serde_json::json!(0.01));
        motion.set("dy", serde_json::json!(0.0));
        plugin.handle(&ctx, motion).await.unwrap();
        plugin.on_disconnected(&ctx).await;

        assert_eq!(*screensaver.released.lock().unwrap(), vec![1]);
    }
}
