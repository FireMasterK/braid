//! `kdeconnect.lock` and `kdeconnect.lock.request` — session lock state.
//!
//! The pair lets either side ask "is your screen locked?" and "lock (or unlock)
//! it". Braid answers from the local session and, when it can, mirrors later
//! changes so the phone's toggle stays in step without polling.
//!
//! The remote state is kept keyed by device id because one plugin instance
//! serves every connected device.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use braid_proto::{Lock, LockRequest, Packet};
use tokio::sync::{Mutex, broadcast};

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

/// How long a mirror task idles before checking whether its device is still
/// connected, so a disconnect is noticed even when the lock never changes.
const IDLE_CHECK: Duration = Duration::from_secs(10);

static METADATA: PluginMetadata = PluginMetadata {
    id: "lock",
    name: "Lock",
    description: "Report and change the device's screen lock state.",
    incoming: &["kdeconnect.lock", "kdeconnect.lock.request"],
    outgoing: &["kdeconnect.lock", "kdeconnect.lock.request"],
    default_enabled: true,
};

/// Keeps the local and remote lock states in step.
#[derive(Debug, Default, Clone)]
pub struct LockPlugin {
    /// Device ids whose local lock changes are being mirrored to the peer.
    watching: Arc<Mutex<HashSet<String>>>,
    /// The lock state each peer last reported.
    remote: Arc<Mutex<HashMap<String, bool>>>,
}

impl LockPlugin {
    /// The lock state a peer last reported, if it has said anything yet.
    pub async fn remote_locked(&self, device_id: &str) -> Option<bool> {
        self.remote.lock().await.get(device_id).copied()
    }

    /// Report the local session's current state to the peer.
    pub async fn send_state(&self, ctx: &PluginContext) -> Result<()> {
        let locked = ctx.services.session.locked().await?;
        ctx.send("kdeconnect.lock", &Lock { is_locked: Some(locked) }).await
    }

    /// Ask the peer to report its state.
    pub async fn request_state(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.lock.request", &LockRequest::state()).await
    }

    /// Ask the peer to lock or unlock.
    pub async fn set_locked(&self, ctx: &PluginContext, locked: bool) -> Result<()> {
        ctx.send("kdeconnect.lock.request", &LockRequest::set(locked)).await
    }

    /// Remember a peer's reported state and tell the D-Bus side.
    async fn record(&self, ctx: &PluginContext, locked: bool) {
        let device_id = ctx.device_id().await;
        let previous = self.remote.lock().await.insert(device_id.clone(), locked);
        if previous != Some(locked) {
            ctx.emit(ManagerEvent::Lock { device_id, locked }).await;
        }
    }
}

#[async_trait]
impl Plugin for LockPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        match packet.type_() {
            "kdeconnect.lock" => {
                let body: Lock = serde_json::from_value(serde_json::Value::Object(packet.body))?;
                if let Some(locked) = body.is_locked {
                    self.record(ctx, locked).await;
                }
                Ok(())
            }
            "kdeconnect.lock.request" => {
                let body: LockRequest =
                    serde_json::from_value(serde_json::Value::Object(packet.body))?;
                if body.request_locked == Some(true) {
                    self.send_state(ctx).await?;
                }
                if let Some(locked) = body.set_locked {
                    if let Err(error) = ctx.services.session.set_locked(locked).await {
                        tracing::warn!(%error, locked, "changing the session lock failed");
                    }
                    // Answer with the state that actually took effect, so the
                    // peer's toggle does not drift when logind refused.
                    self.send_state(ctx).await?;
                }
                Ok(())
            }
            other => {
                tracing::debug!(packet_type = other, "the lock plugin ignored a packet");
                Ok(())
            }
        }
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        let device_id = ctx.device_id().await;

        // Tell the peer where we stand, and ask where it stands.
        self.send_state(ctx).await?;
        self.request_state(ctx).await?;

        let Some(mut changes) = ctx.services.session.subscribe() else {
            return Ok(());
        };
        if !self.watching.lock().await.insert(device_id.clone()) {
            return Ok(());
        }

        let watching = self.watching.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            loop {
                match tokio::time::timeout(IDLE_CHECK, changes.recv()).await {
                    Ok(Ok(locked)) => {
                        if !watching.lock().await.contains(&device_id) {
                            break;
                        }
                        if let Err(error) =
                            ctx.send("kdeconnect.lock", &Lock { is_locked: Some(locked) }).await
                        {
                            tracing::debug!(%error, "reporting a lock change failed");
                            break;
                        }
                    }
                    // A lagged receiver missed events but the next one carries
                    // the current state, so keep going.
                    Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                    Ok(Err(broadcast::error::RecvError::Closed)) => break,
                    // The idle tick is the disconnect check.
                    Err(_) => {
                        if !watching.lock().await.contains(&device_id) {
                            break;
                        }
                    }
                }
            }
        });

        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.watching.lock().await.remove(&device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use braid_desktop::{NullSessionLock, SessionLock};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A session whose lock state the test controls.
    #[derive(Debug, Default)]
    struct FakeSession {
        locked: AtomicBool,
    }

    #[async_trait]
    impl SessionLock for FakeSession {
        async fn locked(&self) -> Result<bool> {
            Ok(self.locked.load(Ordering::SeqCst))
        }

        async fn set_locked(&self, locked: bool) -> Result<()> {
            self.locked.store(locked, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn connecting_reports_state_and_asks_for_the_peers() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("lock-connect").await;
        let plugin = LockPlugin::default();
        plugin.on_connected(&ctx).await.unwrap();

        let state = packets.recv().await.unwrap();
        assert_eq!(state.packet_type, "kdeconnect.lock");
        assert_eq!(state.get("isLocked"), Some(&serde_json::json!(false)));

        let request = packets.recv().await.unwrap();
        assert_eq!(request.packet_type, "kdeconnect.lock.request");
        assert_eq!(request.get("requestLocked"), Some(&serde_json::json!(true)));
    }

    #[tokio::test]
    async fn a_peer_report_is_remembered() {
        let (ctx, _device, _packets, events) = crate::plugin::testing::context("lock-report").await;
        let plugin = LockPlugin::default();
        let mut packet = Packet::new("kdeconnect.lock");
        packet.set("isLocked", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();

        assert_eq!(plugin.remote_locked(&ctx.device_id().await).await, Some(true));
        let event = events.recv().await.unwrap();
        assert!(matches!(event, ManagerEvent::Lock { locked: true, .. }));
    }

    #[tokio::test]
    async fn a_status_request_is_answered_from_the_session() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("lock-status").await;
        let plugin = LockPlugin::default();
        let mut packet = Packet::new("kdeconnect.lock.request");
        packet.set("requestLocked", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();

        let answer = packets.recv().await.unwrap();
        assert_eq!(answer.packet_type, "kdeconnect.lock");
        assert_eq!(answer.get("isLocked"), Some(&serde_json::json!(false)));
    }

    #[tokio::test]
    async fn a_set_request_locks_the_session_and_answers_with_the_result() {
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_session_lock(Arc::new(FakeSession::default()));
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context_with_services("lock-set", services).await;

        let plugin = LockPlugin::default();
        let mut packet = Packet::new("kdeconnect.lock.request");
        packet.set("setLocked", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();

        assert!(ctx.services.session.locked().await.unwrap());
        let answer = packets.recv().await.unwrap();
        assert_eq!(answer.packet_type, "kdeconnect.lock");
        assert_eq!(answer.get("isLocked"), Some(&serde_json::json!(true)));
    }

    #[tokio::test]
    async fn a_failing_session_still_answers_with_its_state() {
        let services = crate::services::DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_session_lock(Arc::new(NullSessionLock));
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context_with_services("lock-null", services).await;

        let plugin = LockPlugin::default();
        let mut packet = Packet::new("kdeconnect.lock.request");
        packet.set("setLocked", serde_json::json!(true));
        plugin.handle(&ctx, packet).await.unwrap();

        let answer = packets.recv().await.unwrap();
        assert_eq!(answer.get("isLocked"), Some(&serde_json::json!(false)));
    }
}
