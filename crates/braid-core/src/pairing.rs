//! The pairing handshake.
//!
//! Pairing is a two-message exchange of `kdeconnect.pair` packets carrying
//! `{"pair": true|false}`. Version 8 adds a `timestamp` so both sides can show
//! the user a verification key derived from their own timestamp, the peer's and
//! both public keys; a mismatch means the connection is not the one the user is
//! looking at, which is how a man in the middle is caught.

use std::time::Duration;

use anyhow::{Result, bail};
use aws_lc_rs::digest::{Context, SHA256};

use crate::config::PROTOCOL_VERSION;

/// How far apart the two clocks may be before pairing is refused.
///
/// Half an hour; a larger skew makes the timestamp meaningless as a shared
/// secret.
pub const MAX_CLOCK_SKEW: Duration = Duration::from_secs(1800);

/// Where a device is in the pairing handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PairState {
    /// No pairing has happened and none was requested.
    #[default]
    Unpaired,
    /// We sent a pair request and are waiting for the peer's answer.
    Requested,
    /// The peer asked us to pair and we have not answered yet.
    Incoming,
    /// Both sides accepted.
    Paired,
}

impl PairState {
    /// Whether the devices are paired.
    pub fn is_paired(self) -> bool {
        matches!(self, Self::Paired)
    }

    /// Whether a pairing exchange is in flight.
    pub fn is_pending(self) -> bool {
        matches!(self, Self::Requested | Self::Incoming)
    }

    /// The wire name, matching `dev.braid.Device1.PairState`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unpaired => "unpaired",
            Self::Requested => "requested",
            Self::Incoming => "incoming",
            Self::Paired => "paired",
        }
    }
}

impl std::fmt::Display for PairState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The eight-character key two devices compare on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationKey(String);

impl VerificationKey {
    /// Derive the key from both public keys and the pairing timestamp.
    ///
    /// The larger public key comes first so both sides compute the same value
    /// without agreeing on an order, and the timestamp is only mixed in for
    /// protocol 8 and later. `timestamp_secs` is the value carried in the
    /// pair packet, which is Unix seconds.
    pub fn compute(
        local_public_key: &[u8],
        remote_public_key: &[u8],
        timestamp_secs: i64,
        protocol_version: i32,
    ) -> Self {
        let (first, second) = if local_public_key >= remote_public_key {
            (local_public_key, remote_public_key)
        } else {
            (remote_public_key, local_public_key)
        };

        let mut hasher = Context::new(&SHA256);
        hasher.update(first);
        hasher.update(second);
        if protocol_version >= PROTOCOL_VERSION {
            hasher.update(timestamp_secs.to_string().as_bytes());
        }

        let digest = hex::encode(hasher.finish());
        Self(digest.chars().take(8).collect())
    }

    /// The key as shown to the user.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for VerificationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Check that a peer's pairing timestamp is close enough to ours.
///
/// `Pair::timestamp_is_sane` in `braid-proto` does the same check for a live
/// packet; this variant is used where the packet and the clock have been
/// separated, which makes it testable without sleeping.
pub fn check_timestamp(peer_timestamp_secs: i64, now_secs: i64) -> Result<()> {
    let skew = (now_secs - peer_timestamp_secs).unsigned_abs();
    if skew > MAX_CLOCK_SKEW.as_secs() {
        bail!(
            "pairing timestamp is {skew}s away from ours, more than the {}s limit",
            MAX_CLOCK_SKEW.as_secs()
        );
    }
    Ok(())
}

/// Decide what to do with an incoming `kdeconnect.pair` packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairDecision {
    /// The peer asked to pair and the user must be prompted.
    AskUser,
    /// The peer accepted our earlier request.
    Accepted,
    /// The peer refused our earlier request.
    Refused,
    /// The peer wants to unpair.
    Unpair,
}

/// Interpret a pair packet's `pair` flag in the context of our own state.
///
/// `None` is returned when the packet carries an unknown `pair` value, which
/// KDE Connect peers do not send but a malformed or hostile one might.
pub fn interpret(pair: Option<bool>, state: PairState) -> Option<PairDecision> {
    match (pair, state) {
        (Some(true), PairState::Requested) => Some(PairDecision::Accepted),
        (Some(false), PairState::Requested) => Some(PairDecision::Refused),
        (Some(true), _) => Some(PairDecision::AskUser),
        (Some(false), PairState::Paired) => Some(PairDecision::Unpair),
        (Some(false), _) => None,
        (None, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEFT: &[u8] = &[1, 2, 3, 4];
    const RIGHT: &[u8] = &[9, 8, 7, 6];

    #[test]
    fn verification_key_matches_the_kde_connect_algorithm() {
        // SHA-256 of the larger public key, the smaller one and the timestamp,
        // truncated to eight hex digits.
        let key = VerificationKey::compute(LEFT, RIGHT, 1_700_000_000, 8);
        assert_eq!(key.as_str(), "6b848f3e");
    }

    #[test]
    fn verification_key_is_order_independent() {
        let a = VerificationKey::compute(LEFT, RIGHT, 1_700_000_000_000, 8);
        let b = VerificationKey::compute(RIGHT, LEFT, 1_700_000_000_000, 8);
        assert_eq!(a, b);
        assert_eq!(a.as_str().len(), 8);
        assert!(a.as_str().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn verification_key_depends_on_the_timestamp_from_version_8() {
        let a = VerificationKey::compute(LEFT, RIGHT, 1_700_000_000_000, 8);
        let b = VerificationKey::compute(LEFT, RIGHT, 1_700_000_000_001, 8);
        assert_ne!(a, b);

        // Before version 8 the timestamp played no part.
        let c = VerificationKey::compute(LEFT, RIGHT, 1_700_000_000_000, 7);
        let d = VerificationKey::compute(LEFT, RIGHT, 1_700_000_000_001, 7);
        assert_eq!(c, d);
    }

    #[test]
    fn verification_key_changes_with_the_keys() {
        let base = VerificationKey::compute(LEFT, RIGHT, 1_000, 8);
        assert_ne!(base, VerificationKey::compute(&[5, 6], RIGHT, 1_000, 8));
        assert_ne!(base, VerificationKey::compute(LEFT, &[5, 6], 1_000, 8));
    }

    #[test]
    fn timestamps_within_the_skew_limit_are_accepted() {
        let now = 1_700_000_000i64;
        assert!(check_timestamp(now, now).is_ok());
        assert!(check_timestamp(now - 1_800, now).is_ok());
        assert!(check_timestamp(now + 1_800, now).is_ok());
        assert!(check_timestamp(now - 1_801, now).is_err());
        assert!(check_timestamp(now + 3_600, now).is_err());
    }

    #[test]
    fn pair_states_have_stable_wire_names() {
        assert_eq!(PairState::default(), PairState::Unpaired);
        assert!(PairState::Paired.is_paired());
        assert!(PairState::Requested.is_pending());
        assert!(PairState::Incoming.is_pending());
        assert!(!PairState::Unpaired.is_pending());
        assert_eq!(PairState::Incoming.to_string(), "incoming");
    }

    #[test]
    fn interprets_pair_packets_against_our_state() {
        assert_eq!(interpret(Some(true), PairState::Requested), Some(PairDecision::Accepted));
        assert_eq!(interpret(Some(false), PairState::Requested), Some(PairDecision::Refused));
        assert_eq!(interpret(Some(true), PairState::Unpaired), Some(PairDecision::AskUser));
        assert_eq!(interpret(Some(true), PairState::Paired), Some(PairDecision::AskUser));
        assert_eq!(interpret(Some(false), PairState::Paired), Some(PairDecision::Unpair));
        assert_eq!(interpret(Some(false), PairState::Unpaired), None);
        assert_eq!(interpret(None, PairState::Requested), None);
    }
}
