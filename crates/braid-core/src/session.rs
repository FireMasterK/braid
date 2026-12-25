//! One live connection: the read loop, the write loop and pairing.
//!
//! Pairing lives here rather than in a plugin because it decides whether the
//! other plugins are allowed to run at all, and because it has to update the
//! trust store atomically with the device state.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use braid_proto::{Packet, Pair};
use crossfire::{AsyncRx, MAsyncTx, mpsc};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::device::{DeviceState, PacketSender, RemoteDevice};
use crate::pairing::{PairDecision, PairState, VerificationKey, interpret};
use crate::plugin::PluginContext;
use crate::plugin_registry::PluginRegistry;
use crate::transport::{Channel, ChannelReceiver, ChannelSender};
use crate::trust::{Certificate, TrustStore};

/// How often the write loop flushes buffered packets with no traffic.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// How long a single write may block before the connection is abandoned.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an ended session waits for its replacement before reporting a
/// disconnect.
///
/// Peers dial again on every identity packet, so a phone that is already
/// connected still opens a second socket about once a minute and closes the
/// first. That gap is a few hundred milliseconds; treating it as a disconnect
/// would make every plugin undo and redo its state on every broadcast.
const REPLACEMENT_GRACE: Duration = Duration::from_secs(2);
/// How often a waiting session looks for its replacement.
const REPLACEMENT_POLL: Duration = Duration::from_millis(100);
/// How long a pairing request stays open before it is forgotten.
pub const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);

type WriteQueue = AsyncRx<mpsc::Array<Packet>>;

/// Which side opened the TCP connection a session runs over.
///
/// Both devices broadcast, so both may dial at the same time and end up with
/// two connections between the same pair. The direction is what lets the two
/// sides agree on which one to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionOrigin {
    /// We dialled the peer after hearing its announcement.
    Dialled,
    /// The peer dialled us and we accepted.
    Accepted,
}

/// A running connection to one device.
#[derive(Debug)]
pub struct Session {
    device_id: String,
    preferred: bool,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Session {
    /// Start the session's tasks.
    ///
    /// The caller must already have stored the peer's identity and certificate
    /// on `device`, and must have recorded the certificate in the trust store.
    pub async fn start(
        channel: Channel,
        device: Arc<RemoteDevice>,
        ctx: PluginContext,
        registry: Arc<PluginRegistry>,
        trust: Arc<TrustStore>,
        certificate: Certificate,
        origin: SessionOrigin,
    ) -> Self {
        let device_id = device.id().await;
        let session_device_id = device_id.clone();

        // A connection is the one both sides keep when it was dialled by the
        // lexicographically smaller device id. The flag is a property of the
        // connection, so both sides compute the same value for it.
        let we_dialled = origin == SessionOrigin::Dialled;
        let preferred = we_dialled == (ctx.config.device.id.as_str() < session_device_id.as_str());

        let (sender, receiver) = channel.split();
        let (queue, queue_rx) = mpsc::bounded_async(128);
        let (shutdown, shutdown_rx) = watch::channel(false);

        // Claim the device before the loop task runs, so the caller can emit a
        // snapshot that already shows the connection. The connection id is kept
        // so the cleanup can tell whether a later session has replaced this one.
        let packet_sender = PacketSender::new(queue.clone());
        let connection = packet_sender.connection_id();
        device.set_address(Some(receiver.remote_addr)).await;
        device.set_sender(Some(packet_sender)).await;
        device.set_state(DeviceState::Connected).await;

        let session_queue = queue.clone();
        let task = tokio::spawn(async move {
            run_session(
                device.clone(),
                ctx.clone(),
                registry.clone(),
                trust,
                certificate,
                sender,
                receiver,
                queue,
                queue_rx,
                shutdown_rx,
            )
            .await;

            // A newer session may already own this device; if so its state and
            // plugins must be left alone.
            let ours = PacketSender::with_connection(session_queue, connection);
            if device.packet_sender().await.is_some_and(|sender| sender.same_channel(&ours)) {
                // A peer that dials again as soon as it sees our identity packet
                // closes its old socket first, so the replacement arrives shortly
                // after the old session ends. Reporting the gap as a disconnect
                // would make every plugin tear down and re-apply its state once
                // per broadcast, so give the replacement a moment to arrive.
                if wait_for_replacement(&device, &ours).await {
                    tracing::debug!(device = %session_device_id, "session replaced");
                    return;
                }
                device.disconnect().await;
                device.set_sender(None).await;
                registry.disconnected(&ctx).await;
            }
            tracing::debug!(device = %session_device_id, "session ended");
        });

        Self { device_id, preferred, shutdown, task }
    }

    /// The device this session talks to.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Whether this is the connection both sides agree to keep when the same
    /// pair is reachable over more than one socket.
    pub fn is_preferred(&self) -> bool {
        self.preferred
    }

    /// Stop the session, closing the channel.
    pub async fn close(self) {
        let _ = self.shutdown.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), self.task).await;
    }
}

/// Whether a newer session claimed `device` within [`REPLACEMENT_GRACE`].
///
/// The poll is short so a replacement is noticed almost immediately: the peer
/// dials before it closes its old socket, so the new session usually exists
/// already by the time the old one notices it ended.
async fn wait_for_replacement(device: &Arc<RemoteDevice>, ours: &PacketSender) -> bool {
    let deadline = tokio::time::Instant::now() + REPLACEMENT_GRACE;
    loop {
        if let Some(sender) = device.packet_sender().await
            && !sender.same_channel(ours)
        {
            return true;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return false;
        }
        tokio::time::sleep(REPLACEMENT_POLL.min(deadline - now)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    device: Arc<RemoteDevice>,
    ctx: PluginContext,
    registry: Arc<PluginRegistry>,
    trust: Arc<TrustStore>,
    certificate: Certificate,
    mut writer: ChannelSender,
    mut reader: ChannelReceiver,
    // Keeps this session's write queue alive for as long as the loop runs.
    _queue_tx: MAsyncTx<mpsc::Array<Packet>>,
    queue_rx: WriteQueue,
    mut shutdown: watch::Receiver<bool>,
) {
    // The plugins announce themselves in a deterministic order, then may send
    // opening requests.
    registry.connected(&ctx).await;

    let mut flush = tokio::time::interval(FLUSH_INTERVAL);
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            queued = queue_rx.recv() => {
                let Ok(packet) = queued else { break };
                match tokio::time::timeout(WRITE_TIMEOUT, writer.send(&packet)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "writing a packet failed");
                        break;
                    }
                    Err(_) => {
                        tracing::warn!("a write blocked for {WRITE_TIMEOUT:?}; closing");
                        break;
                    }
                }
            }
            incoming = reader.recv() => {
                match incoming {
                    Ok(Some(packet)) => {
                        if let Err(error) = handle_packet(
                            &device,
                            &ctx,
                            &registry,
                            &trust,
                            &certificate,
                            packet,
                        ).await {
                            let device_id = device.id().await;
                            tracing::info!(%error, device = %device_id, "packet handling failed");
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        tracing::debug!(%error, "reading a packet failed");
                        break;
                    }
                }
            }
            _ = flush.tick() => {
                if let Err(error) = writer.flush().await {
                    tracing::debug!(%error, "flushing failed");
                    break;
                }
            }
        }
    }
}

async fn handle_packet(
    device: &Arc<RemoteDevice>,
    ctx: &PluginContext,
    registry: &Arc<PluginRegistry>,
    trust: &Arc<TrustStore>,
    certificate: &Certificate,
    packet: Packet,
) -> Result<()> {
    if packet.is("kdeconnect.pair") {
        return handle_pair(device, ctx, registry, trust, certificate, packet).await;
    }
    registry.dispatch(ctx, packet).await.map(|_handled| ())
}

async fn handle_pair(
    device: &Arc<RemoteDevice>,
    ctx: &PluginContext,
    registry: &Arc<PluginRegistry>,
    trust: &Arc<TrustStore>,
    certificate: &Certificate,
    packet: Packet,
) -> Result<()> {
    let pair: Pair = serde_json::from_value(serde_json::Value::Object(packet.body.clone()))?;
    let state = device.pairing().await;
    let Some(decision) = interpret(pair.pair.into(), state) else {
        tracing::debug!(?pair, ?state, "ignoring an inapplicable pair packet");
        return Ok(());
    };

    match decision {
        PairDecision::AskUser => {
            if state == PairState::Paired {
                // Re-confirm rather than prompting again.
                device.send_pair(true).await.ok();
                return Ok(());
            }
            if !pair.timestamp_is_sane() {
                tracing::warn!(timestamp = ?pair.timestamp, "refusing a stale pairing request");
                return Ok(());
            }
            let timestamp = pair.timestamp.unwrap_or_else(braid_proto::now_secs);
            let key = VerificationKey::compute(
                &certificate.public_key_der()?,
                &device.certificate().await.public_key_der,
                timestamp,
                device.identity().await.protocol_version,
            );
            device.set_pairing(PairState::Incoming).await;
            device.set_pairing_timestamp(Some(timestamp)).await;
            device.set_verification_key(Some(key.clone())).await;
            ctx.emit(crate::manager::ManagerEvent::PairRequested {
                device_id: device.id().await,
                device_name: device.name().await,
                verification_key: key.as_str().to_string(),
            })
            .await;
        }
        PairDecision::Accepted => {
            if !pair.timestamp_is_sane() {
                tracing::warn!("accepting a pairing answer with an implausible timestamp");
                return Ok(());
            }
            device.set_pairing(PairState::Paired).await;
            trust.set_paired(&device.id().await, true).await?;
            // Plugins skipped their opening requests while the device was
            // unpaired. Now that the trust decision is in, let them advertise.
            registry.connected(ctx).await;
            ctx.emit(crate::manager::ManagerEvent::PairingFinished {
                device_id: device.id().await,
                paired: true,
            })
            .await;
        }
        PairDecision::Refused => {
            device.set_pairing(PairState::Unpaired).await;
            device.set_verification_key(None).await;
            ctx.emit(crate::manager::ManagerEvent::PairingFinished {
                device_id: device.id().await,
                paired: false,
            })
            .await;
        }
        PairDecision::Unpair => {
            device.set_pairing(PairState::Unpaired).await;
            device.set_verification_key(None).await;
            trust.set_paired(&device.id().await, false).await?;
            ctx.emit(crate::manager::ManagerEvent::Unpaired { device_id: device.id().await }).await;
        }
    }
    Ok(())
}

/// How long a device may stay in `Incoming` before the request expires.
pub fn pairing_expired(requested_at_ms: i64, now_ms: i64) -> bool {
    now_ms.saturating_sub(requested_at_ms) > PAIRING_TIMEOUT.as_millis() as i64
}

#[cfg(test)]
mod tests {
    use braid_proto::{DeviceType, Identity};

    use super::*;

    fn device() -> Arc<RemoteDevice> {
        let identity = Identity::new(
            "0123456789abcdef0123456789abcdef",
            "test-phone",
            DeviceType::new("phone"),
            Vec::new(),
            Vec::new(),
        );
        RemoteDevice::new(identity, crate::transport::PeerCertificate::default()).shared()
    }

    #[tokio::test(start_paused = true)]
    async fn a_replacement_socket_is_not_a_disconnect() {
        let device = device();
        let (queue, _rx) = mpsc::bounded_async(16);
        let ours = PacketSender::new(queue);
        device.set_sender(Some(ours.clone())).await;

        // The peer dials again a moment later, the way a phone does after every
        // identity packet, and its new session claims the device.
        let dialling = device.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let (queue, _rx) = mpsc::bounded_async(16);
            dialling.set_sender(Some(PacketSender::new(queue))).await;
        });

        assert!(wait_for_replacement(&device, &ours).await);
    }

    #[tokio::test(start_paused = true)]
    async fn no_replacement_means_the_session_ended() {
        let device = device();
        let (queue, _rx) = mpsc::bounded_async(16);
        let ours = PacketSender::new(queue);
        device.set_sender(Some(ours.clone())).await;

        assert!(!wait_for_replacement(&device, &ours).await);
    }
}
