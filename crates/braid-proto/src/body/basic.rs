//! Pairing and the simplest packets.

use serde::{Deserialize, Serialize};

/// How long a pairing request stays open, in seconds.
///
/// Peers stop honouring an unanswered request after this window, so a stale
/// request never lingers on the wire.
pub const PAIR_REQUEST_TIMEOUT_SECS: u64 = 30;

/// How far a peer's clock may drift before we refuse the pairing timestamp.
///
/// Half an hour covers the clock skew seen between phones and desktops without
/// letting a replayed request stay valid for long.
pub const PAIR_CLOCK_SKEW_THRESHOLD_SECS: i64 = 1800;

/// `kdeconnect.pair` — request, accept or unpair.
///
/// Protocol v8 made `timestamp` mandatory so the verification key can bind the
/// pairing attempt to a point in time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pair {
    /// `true` to request or accept, `false` to unpair.
    pub pair: bool,
    /// Unix seconds. Always sent by us for protocol 8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
}

impl Pair {
    /// A request or acceptance carrying the current time.
    pub fn request(pair: bool) -> Self {
        Self { pair, timestamp: Some(now_secs()) }
    }

    /// An unpair notification. Protocol v8 has no meaning for a timestamp here.
    pub fn unpair() -> Self {
        Self { pair: false, timestamp: None }
    }

    /// Returns `true` when the peer's timestamp is within the skew threshold.
    pub fn timestamp_is_sane(&self) -> bool {
        match self.timestamp {
            Some(timestamp) => (now_secs() - timestamp).abs() <= PAIR_CLOCK_SKEW_THRESHOLD_SECS,
            // Protocol 7 peers and older omit the field entirely.
            None => true,
        }
    }
}

/// `kdeconnect.ping` — an optional message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ping {
    /// Free text shown next to the notification on the peer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl Ping {
    /// A ping with no message.
    pub fn empty() -> Self {
        Self::default()
    }

    /// A ping carrying a message.
    pub fn with_message(message: impl Into<String>) -> Self {
        Self { message: Some(message.into()) }
    }
}

/// Current Unix time in seconds.
pub fn now_secs() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_carries_a_timestamp() {
        let pair = Pair::request(true);
        assert!(pair.pair);
        assert!(pair.timestamp.is_some());
        assert!(pair.timestamp_is_sane());
    }

    #[test]
    fn unpair_omits_the_timestamp() {
        let pair = Pair::unpair();
        let json = serde_json::to_value(&pair).unwrap();
        assert_eq!(json, serde_json::json!({"pair": false}));
    }

    #[test]
    fn rejects_implausible_timestamps() {
        let stale =
            Pair { pair: true, timestamp: Some(now_secs() - PAIR_CLOCK_SKEW_THRESHOLD_SECS - 1) };
        assert!(!stale.timestamp_is_sane());

        let no_timestamp = Pair { pair: true, timestamp: None };
        assert!(no_timestamp.timestamp_is_sane());
    }

    #[test]
    fn ping_body_is_configurable() {
        assert_eq!(serde_json::to_value(Ping::empty()).unwrap(), serde_json::json!({}));
        assert_eq!(
            serde_json::to_value(Ping::with_message("hi")).unwrap(),
            serde_json::json!({"message": "hi"})
        );
    }
}
