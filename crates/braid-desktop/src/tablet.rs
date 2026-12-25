//! A virtual drawing tablet, fed by a peer's stylus.
//!
//! The `kdeconnect.digitizer` family lets a phone act as a drawing tablet for
//! the desktop: the phone opens a session with its surface size, then streams
//! pen positions and pressure. On Linux the only way to expose that to
//! applications is a `uinput` device that libinput picks up like real hardware.
//!
//! Creating the device needs write access to `/dev/uinput`, which udev grants
//! to the seat by default on most distributions. When it is unavailable the
//! injector degrades to [`NullTablet`], so the protocol still works and only
//! the local drawing stops.

use std::fmt::Debug;
use std::sync::Mutex;

use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, EventType, InputEvent, KeyCode, UinputAbsSetup,
};

/// The kernel's absolute axis range for a tablet.
const AXIS_MAX: i32 = 32767;
/// The kernel's pressure range for a tablet.
const PRESSURE_MAX: i32 = 4095;

/// Which end of the stylus is touching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabletTool {
    /// The pen tip.
    Pen,
    /// The eraser end.
    Rubber,
}

/// One pen event from a peer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TabletEvent {
    /// Whether the tool is in range.
    pub active: bool,
    /// Whether the tool is touching the surface.
    pub touching: bool,
    /// Which tool is in use.
    pub tool: TabletTool,
    /// Horizontal position within the session's surface.
    pub x: f64,
    /// Vertical position within the session's surface.
    pub y: f64,
    /// Pressure, 0.0 through 1.0.
    pub pressure: f64,
}

/// The surface a session draws on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabletSession {
    /// Surface width in the peer's units.
    pub width: i64,
    /// Surface height in the peer's units.
    pub height: i64,
}

/// Where digitizer input is sent.
pub trait TabletInjector: Send + Sync + Debug {
    /// Open a session with the given surface size.
    fn start(&self, session: TabletSession) -> Result<()>;
    /// Close the current session and remove the device.
    fn end(&self) -> Result<()>;
    /// Inject one pen event.
    fn event(&self, event: TabletEvent) -> Result<()>;
}

/// An injector that drops everything, for sessions without `/dev/uinput`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullTablet;

impl TabletInjector for NullTablet {
    fn start(&self, _session: TabletSession) -> Result<()> {
        Ok(())
    }

    fn end(&self) -> Result<()> {
        Ok(())
    }

    fn event(&self, _event: TabletEvent) -> Result<()> {
        Ok(())
    }
}

/// A real `uinput` tablet.
#[derive(Debug, Default)]
pub struct UinputTablet {
    device: Mutex<Option<VirtualDevice>>,
    surface: Mutex<Option<TabletSession>>,
}

impl UinputTablet {
    /// Build an injector, or fall back to a no-op when `uinput` is missing.
    pub fn open() -> std::sync::Arc<dyn TabletInjector> {
        match std::fs::OpenOptions::new().write(true).open("/dev/uinput") {
            Ok(_) => std::sync::Arc::new(Self::default()),
            Err(error) => {
                tracing::debug!(%error, "uinput unavailable, digitizer input will be dropped");
                std::sync::Arc::new(NullTablet)
            }
        }
    }

    fn create_device() -> Result<VirtualDevice> {
        let mut keys = AttributeSet::<KeyCode>::new();
        keys.insert(KeyCode::BTN_TOOL_PEN);
        keys.insert(KeyCode::BTN_TOOL_RUBBER);
        keys.insert(KeyCode::BTN_TOUCH);

        let axes =
            [AbsoluteAxisCode::ABS_X, AbsoluteAxisCode::ABS_Y, AbsoluteAxisCode::ABS_PRESSURE];

        let mut builder = VirtualDevice::builder()
            .context("opening /dev/uinput")?
            .name("braid virtual tablet")
            .with_keys(&keys)
            .context("enabling tablet buttons")?;
        for axis in axes {
            let maximum =
                if axis == AbsoluteAxisCode::ABS_PRESSURE { PRESSURE_MAX } else { AXIS_MAX };
            let info = AbsInfo::new(0, 0, maximum, 0, 0, 0);
            builder = builder
                .with_absolute_axis(&UinputAbsSetup::new(axis, info))
                .with_context(|| format!("enabling {axis:?}"))?;
        }
        builder.build().context("creating the virtual tablet")
    }
}

/// Scale a position within `extent` onto the kernel's absolute axis range.
///
/// ABS axes are 0..32767; the peer's surface is in its own units, so every
/// position is scaled rather than clamped to a guessed resolution.
fn scale(position: f64, extent: i64) -> i32 {
    let extent = extent.max(1) as f64;
    let scaled = (position / extent * f64::from(AXIS_MAX)).round();
    scaled.clamp(0.0, f64::from(AXIS_MAX)) as i32
}

impl TabletInjector for UinputTablet {
    fn start(&self, session: TabletSession) -> Result<()> {
        let mut device = self.device.lock().unwrap();
        if device.is_some() {
            return Ok(());
        }
        *device = Some(Self::create_device()?);
        *self.surface.lock().unwrap() = Some(session);
        Ok(())
    }

    fn end(&self) -> Result<()> {
        let mut device = self.device.lock().unwrap();
        *self.surface.lock().unwrap() = None;
        // Dropping the device closes the descriptor, which removes it.
        device.take();
        Ok(())
    }

    fn event(&self, event: TabletEvent) -> Result<()> {
        let mut device = self.device.lock().unwrap();
        let Some(device) = device.as_mut() else {
            return Ok(());
        };
        let surface = self.surface.lock().unwrap().unwrap_or(TabletSession { width: 1, height: 1 });
        let tool = match event.tool {
            TabletTool::Pen => KeyCode::BTN_TOOL_PEN,
            TabletTool::Rubber => KeyCode::BTN_TOOL_RUBBER,
        };
        let events = [
            InputEvent::new(EventType::KEY.0, tool.0, i32::from(event.active)),
            InputEvent::new(EventType::KEY.0, KeyCode::BTN_TOUCH.0, i32::from(event.touching)),
            InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_X.0,
                scale(event.x, surface.width),
            ),
            InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_Y.0,
                scale(event.y, surface.height),
            ),
            InputEvent::new(
                EventType::ABSOLUTE.0,
                AbsoluteAxisCode::ABS_PRESSURE.0,
                (event.pressure.clamp(0.0, 1.0) * f64::from(PRESSURE_MAX)).round() as i32,
            ),
        ];
        // `emit` terminates the batch with a SYN_REPORT.
        device.emit(&events).context("writing a tablet event")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_scale_onto_the_absolute_axis() {
        assert_eq!(scale(0.0, 100), 0);
        assert_eq!(scale(50.0, 100), 16384);
        assert_eq!(scale(100.0, 100), 32767);
        assert_eq!(scale(200.0, 100), 32767, "a peer may overshoot the surface");
        assert_eq!(scale(-5.0, 100), 0);
        assert_eq!(scale(5.0, 0), 32767, "a zero extent cannot divide");
    }

    #[test]
    fn the_null_tablet_accepts_everything() {
        let tablet = NullTablet;
        tablet.start(TabletSession { width: 100, height: 100 }).unwrap();
        tablet
            .event(TabletEvent {
                active: true,
                touching: true,
                tool: TabletTool::Pen,
                x: 1.0,
                y: 2.0,
                pressure: 0.5,
            })
            .unwrap();
        tablet.end().unwrap();
    }
}
