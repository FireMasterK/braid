//! Remote pointer and keyboard injection.
//!
//! GNOME exposes `org.gnome.Mutter.RemoteDesktop`, which needs no elevated
//! privileges and works under Wayland. `ydotool` is used when Mutter's service
//! is unavailable (for example on non-GNOME sessions), and a no-op provider
//! keeps the daemon running when neither exists.
//!
//! `NotifyPointerMotionRelative` is used rather than the absolute variant so no
//! screen-cast stream has to be negotiated.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use braid_proto::{InputEvent, Modifiers, PointerButton, evdev_for_special_key, keysym_for_char};
use tokio::process::Command;
use zbus::OwnedObjectPath;
use zbus::{Connection, proxy};

/// X11 keysyms for the modifier keys.
const KEYSYM_ALT_L: u32 = 0xffe9;
const KEYSYM_CONTROL_L: u32 = 0xffe3;
const KEYSYM_SHIFT_L: u32 = 0xffe1;
const KEYSYM_SUPER_L: u32 = 0xffeb;

/// How long an idle Mutter session is kept before it is torn down.
const SESSION_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Injects input into the local desktop.
#[async_trait]
pub trait RemoteInput: Send + Sync + std::fmt::Debug {
    /// Apply one event from the peer.
    async fn dispatch(&self, event: InputEvent) -> Result<()>;

    /// Release anything currently held, called when a peer disconnects.
    async fn release_all(&self) -> Result<()>;
}

/// A provider that does nothing, used when no backend is available.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullRemoteInput;

#[async_trait]
impl RemoteInput for NullRemoteInput {
    async fn dispatch(&self, _event: InputEvent) -> Result<()> {
        Ok(())
    }

    async fn release_all(&self) -> Result<()> {
        Ok(())
    }
}

#[proxy(
    interface = "org.gnome.Mutter.RemoteDesktop",
    default_service = "org.gnome.Mutter.RemoteDesktop",
    default_path = "/org/gnome/Mutter/RemoteDesktop"
)]
trait MutterRemoteDesktop {
    /// Create an input-injection session.
    fn create_session(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.gnome.Mutter.RemoteDesktop.Session",
    default_service = "org.gnome.Mutter.RemoteDesktop"
)]
trait MutterRemoteSession {
    /// Start accepting input.
    fn start(&self) -> zbus::Result<()>;
    /// Stop accepting input.
    fn stop(&self) -> zbus::Result<()>;
    /// Move the pointer by a relative amount.
    fn notify_pointer_motion_relative(&self, dx: f64, dy: f64) -> zbus::Result<()>;
    /// Press or release a pointer button, by evdev code.
    fn notify_pointer_button(&self, button: i32, state: bool) -> zbus::Result<()>;
    /// Scroll by a number of wheel steps.
    fn notify_pointer_axis_discrete(&self, axis: u32, steps: i32) -> zbus::Result<()>;
    /// Press or release a key, by X11 keysym.
    fn notify_keyboard_keysym(&self, keysym: u32, state: bool) -> zbus::Result<()>;
}

#[derive(Debug)]
struct MutterSession {
    path: OwnedObjectPath,
    last_used: std::time::Instant,
}

/// Build a proxy for one Mutter session object.
///
/// Mutter exports session objects under its own service name at a path it
/// chooses, so the proxy has to be told the service explicitly. A proxy built
/// without a destination fails before any call is made, which is how remote
/// input silently stopped working.
async fn session_proxy(
    connection: &Connection,
    path: OwnedObjectPath,
) -> Result<MutterRemoteSessionProxy<'static>> {
    Ok(MutterRemoteSessionProxy::builder(connection).path(path).build().await?)
}

/// Injects input through Mutter's remote desktop API.
#[derive(Debug)]
pub struct MutterRemoteInput {
    connection: Connection,
    session: tokio::sync::Mutex<Option<MutterSession>>,
}

impl MutterRemoteInput {
    /// Connect to the session bus.
    pub async fn connect() -> Result<Self> {
        Ok(Self {
            connection: Connection::session().await?,
            session: tokio::sync::Mutex::new(None),
        })
    }

    /// Whether Mutter's remote desktop service is present.
    pub async fn available() -> bool {
        match Connection::session().await {
            Ok(connection) => MutterRemoteDesktopProxy::new(&connection).await.is_ok(),
            Err(_) => false,
        }
    }

    /// Ensure a started session exists, restarting an expired one.
    async fn session(&self) -> Result<MutterRemoteSessionProxy<'static>> {
        let mut guard = self.session.lock().await;

        if let Some(existing) = guard.as_ref() {
            if existing.last_used.elapsed() < SESSION_IDLE_TIMEOUT
                && let Ok(proxy) = self.session_proxy(existing.path.clone()).await
            {
                if let Some(existing) = guard.as_mut() {
                    existing.last_used = std::time::Instant::now();
                }
                return Ok(proxy);
            }
            let _ = self.stop_session(&existing.path).await;
            *guard = None;
        }

        let path = self.create_started_session().await?;
        let proxy = self.session_proxy(path.clone()).await?;
        *guard = Some(MutterSession { path, last_used: std::time::Instant::now() });
        Ok(proxy)
    }

    async fn create_started_session(&self) -> Result<OwnedObjectPath> {
        let desktop = MutterRemoteDesktopProxy::new(&self.connection)
            .await
            .context("Mutter remote desktop is unavailable")?;
        let path = desktop.create_session().await.context("creating session")?;

        let session = self.session_proxy(path.clone()).await?;
        session.start().await.context("starting session")?;
        Ok(path)
    }

    async fn session_proxy(
        &self,
        path: OwnedObjectPath,
    ) -> Result<MutterRemoteSessionProxy<'static>> {
        session_proxy(&self.connection, path).await
    }

    async fn stop_session(&self, path: &OwnedObjectPath) -> Result<()> {
        let session = self.session_proxy(path.clone()).await?;
        session.stop().await.context("stopping session")?;
        Ok(())
    }

    async fn send_modifiers(
        &self,
        session: &MutterRemoteSessionProxy<'_>,
        modifiers: Modifiers,
        pressed: bool,
    ) -> Result<()> {
        if modifiers.alt {
            session.notify_keyboard_keysym(KEYSYM_ALT_L, pressed).await?;
        }
        if modifiers.ctrl {
            session.notify_keyboard_keysym(KEYSYM_CONTROL_L, pressed).await?;
        }
        if modifiers.shift {
            session.notify_keyboard_keysym(KEYSYM_SHIFT_L, pressed).await?;
        }
        if modifiers.super_key {
            session.notify_keyboard_keysym(KEYSYM_SUPER_L, pressed).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl RemoteInput for MutterRemoteInput {
    async fn dispatch(&self, event: InputEvent) -> Result<()> {
        let session = self.session().await?;

        match event {
            InputEvent::PointerMotion { dx, dy } => {
                session.notify_pointer_motion_relative(dx, dy).await?;
            }
            InputEvent::Scroll { dx, dy } => {
                // Mutter takes discrete wheel steps; the peer sends screen
                // fractions, so any non-zero value is one step.
                let steps = if dy.abs() >= dx.abs() { dy } else { dx };
                if steps != 0.0 {
                    let axis = if dy.abs() >= dx.abs() { 0 } else { 1 };
                    let count = if steps > 0.0 { 1 } else { -1 };
                    session.notify_pointer_axis_discrete(axis, count).await?;
                }
            }
            InputEvent::Button { button, pressed } => {
                session.notify_pointer_button(button.evdev() as i32, pressed).await?;
            }
            InputEvent::Key { keysym, pressed, modifiers } => {
                if pressed {
                    self.send_modifiers(&session, modifiers, true).await?;
                }
                session.notify_keyboard_keysym(keysym, pressed).await?;
                if !pressed {
                    self.send_modifiers(&session, modifiers, false).await?;
                }
            }
            InputEvent::Character { character, modifiers } => {
                self.send_modifiers(&session, modifiers, true).await?;
                for c in character.chars() {
                    let keysym = keysym_for_char(c);
                    session.notify_keyboard_keysym(keysym, true).await?;
                    session.notify_keyboard_keysym(keysym, false).await?;
                }
                self.send_modifiers(&session, modifiers, false).await?;
            }
            InputEvent::KeyboardState { .. } => {}
        }
        Ok(())
    }

    async fn release_all(&self) -> Result<()> {
        let mut guard = self.session.lock().await;
        if let Some(existing) = guard.take() {
            let _ = self.stop_session(&existing.path).await;
        }
        Ok(())
    }
}

/// Injects input by shelling out to `ydotool`.
#[derive(Debug, Clone, Default)]
pub struct YdotoolRemoteInput;

impl YdotoolRemoteInput {
    /// Whether `ydotool` is on `PATH`.
    pub async fn available() -> bool {
        Command::new("ydotool")
            .arg("--help")
            .status()
            .await
            .map(|status| status.success())
            .unwrap_or(false)
    }

    async fn run(args: &[&str]) -> Result<()> {
        let status =
            Command::new("ydotool").args(args).status().await.context("running ydotool")?;
        if !status.success() {
            anyhow::bail!("ydotool {} failed with {status}", args.join(" "));
        }
        Ok(())
    }
}

#[async_trait]
impl RemoteInput for YdotoolRemoteInput {
    async fn dispatch(&self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::PointerMotion { dx, dy } => {
                // ydotool works in pixels; the peer sends screen fractions, so
                // scale by a nominal 1080p surface.
                let x = (dx * 1920.0).round() as i64;
                let y = (dy * 1080.0).round() as i64;
                Self::run(&["mousemove", "-x", &x.to_string(), "-y", &y.to_string()]).await
            }
            InputEvent::Scroll { dy, .. } => {
                let steps = if dy > 0.0 { "-1" } else { "1" };
                Self::run(&["mousemove", "-w", steps]).await
            }
            InputEvent::Button { button, pressed } => {
                let code = match button {
                    PointerButton::Left => "0x40",
                    PointerButton::Middle => "0x42",
                    PointerButton::Right => "0x41",
                };
                if pressed { Self::run(&["click", code]).await } else { Ok(()) }
            }
            InputEvent::Key { keysym, pressed, modifiers } => {
                if !pressed {
                    return Ok(());
                }
                let Some(keycode) = evdev_keycode_for_keysym(keysym) else {
                    return Ok(());
                };
                let mut args = vec!["key".to_string()];
                if modifiers.ctrl {
                    args.push("29:1".into());
                }
                if modifiers.shift {
                    args.push("42:1".into());
                }
                if modifiers.alt {
                    args.push("56:1".into());
                }
                if modifiers.super_key {
                    args.push("125:1".into());
                }
                args.push(format!("{keycode}:1"));
                args.push(format!("{keycode}:0"));
                if modifiers.super_key {
                    args.push("125:0".into());
                }
                if modifiers.alt {
                    args.push("56:0".into());
                }
                if modifiers.shift {
                    args.push("42:0".into());
                }
                if modifiers.ctrl {
                    args.push("29:0".into());
                }
                let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
                Self::run(&borrowed).await
            }
            InputEvent::Character { character, .. } => Self::run(&["type", &character]).await,
            InputEvent::KeyboardState { .. } => Ok(()),
        }
    }

    async fn release_all(&self) -> Result<()> {
        Ok(())
    }
}

/// Map an X11 keysym onto the evdev keycode `ydotool` understands.
///
/// Only the KDE Connect special keys are covered; a symbol outside that set is
/// dropped rather than guessed at, because a wrong keycode types the wrong
/// character into whatever window has focus.
fn evdev_keycode_for_keysym(keysym: u32) -> Option<u32> {
    (1..=braid_proto::MAX_SPECIAL_KEY).find_map(|code| {
        (braid_proto::keysym_for_special_key(code) == Some(keysym))
            .then(|| evdev_for_special_key(code))
            .flatten()
    })
}

/// Injects input through Mutter when possible, falling back to `ydotool`.
#[derive(Debug)]
pub struct AutoRemoteInput {
    inner: Arc<dyn RemoteInput>,
}

impl AutoRemoteInput {
    /// Pick the best available backend.
    pub async fn detect() -> Self {
        if MutterRemoteInput::available().await {
            match MutterRemoteInput::connect().await {
                Ok(input) => {
                    return Self { inner: Arc::new(input) };
                }
                Err(error) => tracing::debug!(%error, "Mutter remote input unavailable"),
            }
        }

        if YdotoolRemoteInput::available().await {
            tracing::info!("using ydotool for remote input");
            return Self { inner: Arc::new(YdotoolRemoteInput) };
        }

        tracing::warn!("no remote input backend available; mousepad disabled");
        Self { inner: Arc::new(NullRemoteInput) }
    }

    /// Wrap a specific backend, used by tests.
    pub fn with(inner: Arc<dyn RemoteInput>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl RemoteInput for AutoRemoteInput {
    async fn dispatch(&self, event: InputEvent) -> Result<()> {
        self.inner.dispatch(event).await
    }

    async fn release_all(&self) -> Result<()> {
        self.inner.release_all().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn null_input_accepts_everything() {
        let input = NullRemoteInput;
        input.dispatch(InputEvent::PointerMotion { dx: 0.1, dy: 0.1 }).await.unwrap();
        input
            .dispatch(InputEvent::Button { button: PointerButton::Left, pressed: true })
            .await
            .unwrap();
        input.release_all().await.unwrap();
    }

    #[test]
    fn keysyms_map_back_to_evdev_codes() {
        assert_eq!(evdev_keycode_for_keysym(0xff08), Some(14)); // BackSpace
        assert_eq!(evdev_keycode_for_keysym(0xff0d), Some(28)); // Return
        assert_eq!(evdev_keycode_for_keysym(0xff1b), Some(1)); // Escape
        assert_eq!(evdev_keycode_for_keysym(0xffbe), Some(59)); // F1
        assert_eq!(evdev_keycode_for_keysym(0x61), None); // 'a' is not covered
    }

    #[tokio::test]
    async fn auto_input_always_has_a_backend() {
        let input = AutoRemoteInput::detect().await;
        // Whatever the environment, dispatching must not panic.
        input.release_all().await.unwrap();
    }

    #[tokio::test]
    async fn a_session_proxy_names_its_service() {
        // A proxy without a destination cannot be constructed at all, so this
        // covers the mutation that broke every remote-input event.
        let Ok(connection) = Connection::session().await else {
            // No session bus in this environment; there is nothing to build.
            return;
        };
        let path = OwnedObjectPath::try_from("/org/gnome/Mutter/RemoteDesktop/Session/braid_test")
            .expect("a valid object path");
        let proxy = session_proxy(&connection, path).await.expect("a session proxy is buildable");
        assert_eq!(proxy.inner().destination(), "org.gnome.Mutter.RemoteDesktop");
    }
}
