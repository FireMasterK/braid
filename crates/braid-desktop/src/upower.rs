//! Battery state, sourced from UPower's `DisplayDevice`.
//!
//! UPower aggregates every battery into `DisplayDevice`, which is exactly the
//! single percentage the `kdeconnect.battery` packet wants.

use std::sync::Arc;

use async_trait::async_trait;
use zbus::proxy;

/// A snapshot of the local battery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryState {
    /// Charge percentage, 0-100.
    pub charge: i64,
    /// Whether the machine is plugged in and charging.
    pub charging: bool,
}

impl Default for BatteryState {
    fn default() -> Self {
        Self { charge: 100, charging: false }
    }
}

/// Where the `kdeconnect.battery` plugin gets its numbers.
#[async_trait]
pub trait BatteryProvider: Send + Sync + std::fmt::Debug {
    /// Read the current battery state.
    async fn battery(&self) -> anyhow::Result<BatteryState>;
}

/// A provider for machines with no battery at all, such as desktops.
///
/// Reports a full, non-charging battery, which is the sane answer when the
/// machine has no battery at all.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullBattery;

#[async_trait]
impl BatteryProvider for NullBattery {
    async fn battery(&self) -> anyhow::Result<BatteryState> {
        Ok(BatteryState::default())
    }
}

#[proxy(
    interface = "org.freedesktop.UPower.Device",
    default_service = "org.freedesktop.UPower",
    default_path = "/org/freedesktop/UPower/devices/DisplayDevice"
)]
trait DisplayDevice {
    /// Charge percentage.
    #[zbus(property)]
    fn percentage(&self) -> zbus::Result<f64>;

    /// `UPowerDeviceState`: 1 charging, 2 discharging, 4 fully charged, 0 unknown.
    #[zbus(property)]
    fn state(&self) -> zbus::Result<u32>;

    /// Whether there is a battery at all.
    #[zbus(property)]
    fn is_present(&self) -> zbus::Result<bool>;
}

/// UPower's `DisplayDevice` over the session (or system) bus.
#[derive(Debug)]
pub struct UPowerBattery {
    proxy: DisplayDeviceProxy<'static>,
}

impl UPowerBattery {
    /// Connect to UPower on the system bus.
    ///
    /// The desktop session normally has access to the system bus' UPower; when
    /// it does not, callers should fall back to [`NullBattery`].
    pub async fn connect() -> anyhow::Result<Self> {
        let connection = zbus::Connection::system().await?;
        let proxy = DisplayDeviceProxy::new(&connection).await?;
        Ok(Self { proxy })
    }
}

#[async_trait]
impl BatteryProvider for UPowerBattery {
    async fn battery(&self) -> anyhow::Result<BatteryState> {
        let present = self.proxy.is_present().await.unwrap_or(true);
        if !present {
            return Ok(BatteryState::default());
        }

        let percentage = self.proxy.percentage().await.unwrap_or(100.0);
        let state = self.proxy.state().await.unwrap_or(0);

        Ok(BatteryState {
            charge: percentage.round().clamp(0.0, 100.0) as i64,
            // 1 is "charging"; 4 is "fully charged", which reads as plugged in.
            charging: state == 1 || state == 4,
        })
    }
}

/// Build the best battery provider this machine can offer.
pub async fn upower_battery() -> Arc<dyn BatteryProvider> {
    match UPowerBattery::connect().await {
        Ok(battery) => Arc::new(battery),
        Err(error) => {
            tracing::debug!(%error, "UPower unavailable, reporting a static battery");
            Arc::new(NullBattery)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn null_battery_reports_full_and_idle() {
        let state = NullBattery.battery().await.unwrap();
        assert_eq!(state, BatteryState::default());
        assert_eq!(state.charge, 100);
        assert!(!state.charging);
    }
}
