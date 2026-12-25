//! Battery status exchange.

use serde::{Deserialize, Serialize};

/// How a battery status change came about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThresholdEvent {
    /// No threshold was crossed.
    None,
    /// The battery dropped below the low threshold.
    Low,
    /// The battery rose above the full threshold.
    Full,
}

impl From<i64> for ThresholdEvent {
    fn from(value: i64) -> Self {
        match value {
            1 => ThresholdEvent::Low,
            2 => ThresholdEvent::Full,
            _ => ThresholdEvent::None,
        }
    }
}

impl From<ThresholdEvent> for i64 {
    fn from(value: ThresholdEvent) -> Self {
        match value {
            ThresholdEvent::None => 0,
            ThresholdEvent::Low => 1,
            ThresholdEvent::Full => 2,
        }
    }
}

/// `kdeconnect.battery` — a peer's battery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatteryStatus {
    /// Charge percentage, 0-100.
    #[serde(default)]
    pub current_charge: i64,
    /// Whether the device is plugged in and charging.
    #[serde(default)]
    pub is_charging: bool,
    /// A [`ThresholdEvent`] encoded as an integer.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub threshold_event: i64,
}

impl BatteryStatus {
    /// Build a status packet body.
    pub fn new(current_charge: i64, is_charging: bool) -> Self {
        Self { current_charge: current_charge.clamp(0, 100), is_charging, threshold_event: 0 }
    }

    /// The threshold event, decoded.
    pub fn threshold(&self) -> ThresholdEvent {
        ThresholdEvent::from(self.threshold_event)
    }
}

/// `kdeconnect.battery.request` — ask for the peer's battery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatteryRequest {
    /// Always `true` in practice.
    #[serde(default = "yes")]
    pub request: bool,
}

impl Default for BatteryRequest {
    fn default() -> Self {
        Self { request: true }
    }
}

fn yes() -> bool {
    true
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_uses_camel_case_keys() {
        let json = serde_json::to_value(BatteryStatus {
            current_charge: 42,
            is_charging: true,
            threshold_event: 0,
        })
        .unwrap();
        assert_eq!(json, serde_json::json!({"currentCharge": 42, "isCharging": true}));
    }

    #[test]
    fn status_tolerates_a_missing_threshold_event() {
        let status: BatteryStatus =
            serde_json::from_value(serde_json::json!({"currentCharge": 7})).unwrap();
        assert_eq!(status.current_charge, 7);
        assert!(!status.is_charging);
        assert_eq!(status.threshold(), ThresholdEvent::None);
    }

    #[test]
    fn threshold_events_round_trip() {
        for event in [ThresholdEvent::None, ThresholdEvent::Low, ThresholdEvent::Full] {
            let code: i64 = event.into();
            assert_eq!(ThresholdEvent::from(code), event);
        }
        assert_eq!(ThresholdEvent::from(99), ThresholdEvent::None);
    }

    #[test]
    fn charge_is_clamped() {
        assert_eq!(BatteryStatus::new(150, false).current_charge, 100);
        assert_eq!(BatteryStatus::new(-5, false).current_charge, 0);
    }

    #[test]
    fn request_defaults_to_true() {
        assert_eq!(
            serde_json::to_value(BatteryRequest::default()).unwrap(),
            serde_json::json!({"request": true})
        );
    }
}
