//! Session lock state and control, sourced from systemd-logind.
//!
//! The `kdeconnect.lock` family is about the *session* lock, not about
//! suspending: a phone can ask whether the desktop is locked, and can ask it to
//! lock or unlock. logind publishes exactly that on `org.freedesktop.login1`
//! (`LockedHint` plus `Lock()`/`Unlock()` on the session object), which works
//! the same on GNOME, KDE and every other logind-based session.
//!
//! `LockedHint` is a hint rather than a guarantee, but it is what every peer
//! implementation reports, and reading it costs one property call.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::broadcast;
use zbus::proxy;

/// Where the lock plugin reads and changes the local session's lock state.
#[async_trait]
pub trait SessionLock: Send + Sync + std::fmt::Debug {
    /// Whether the session is currently locked.
    async fn locked(&self) -> Result<bool>;

    /// Lock or unlock the session.
    async fn set_locked(&self, locked: bool) -> Result<()>;

    /// A stream of lock state changes, when the provider can report them.
    ///
    /// The receiver is always one state behind at worst; the caller is expected
    /// to read [`SessionLock::locked`] once after subscribing so a change that
    /// lands in between is not missed.
    fn subscribe(&self) -> Option<broadcast::Receiver<bool>> {
        None
    }
}

/// A provider for sessions with no logind, such as a headless test.
///
/// Reports an unlocked session and refuses to change it, so the plugin can
/// still answer a status request.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSessionLock;

#[async_trait]
impl SessionLock for NullSessionLock {
    async fn locked(&self) -> Result<bool> {
        Ok(false)
    }

    async fn set_locked(&self, _locked: bool) -> Result<()> {
        bail!("no session manager is available")
    }
}

#[proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1"
)]
trait LogindManager {
    /// The session object belonging to a process.
    fn get_session_by_pid(&self, pid: u32) -> zbus::Result<zbus::OwnedObjectPath>;
}

#[proxy(interface = "org.freedesktop.login1.Session", default_service = "org.freedesktop.login1")]
trait LogindSession {
    /// Whether the session is locked.
    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;

    /// Lock the session.
    fn lock(&self) -> zbus::Result<()>;

    /// Unlock the session.
    fn unlock(&self) -> zbus::Result<()>;
}

/// logind's view of the current session.
#[derive(Debug)]
pub struct LogindSessionLock {
    proxy: LogindSessionProxy<'static>,
    changes: broadcast::Sender<bool>,
}

impl LogindSessionLock {
    /// Connect to logind on the system bus and locate this process's session.
    pub async fn connect() -> Result<Self> {
        let connection = zbus::Connection::system()
            .await
            .context("connecting to the system bus for the session lock")?;
        let manager = LogindManagerProxy::new(&connection)
            .await
            .context("reaching systemd-logind's manager object")?;
        let path = manager
            .get_session_by_pid(std::process::id())
            .await
            .context("asking logind for this process's session")?;
        let proxy = LogindSessionProxy::builder(&connection)
            .path(path)
            .build()
            .await
            .context("reaching this session's logind object")?;

        let (changes, _) = broadcast::channel(16);
        let mut stream = proxy.receive_locked_hint_changed().await;
        let sender = changes.clone();
        tokio::spawn(async move {
            while let Some(change) = stream.next().await {
                if let Ok(locked) = change.get().await {
                    // A send failure only means nobody is subscribed.
                    let _ = sender.send(locked);
                }
            }
        });

        Ok(Self { proxy, changes })
    }
}

#[async_trait]
impl SessionLock for LogindSessionLock {
    async fn locked(&self) -> Result<bool> {
        self.proxy.locked_hint().await.context("reading the session's LockedHint")
    }

    async fn set_locked(&self, locked: bool) -> Result<()> {
        if locked {
            self.proxy.lock().await.context("asking logind to lock the session")
        } else {
            self.proxy.unlock().await.context("asking logind to unlock the session")
        }
    }

    fn subscribe(&self) -> Option<broadcast::Receiver<bool>> {
        Some(self.changes.subscribe())
    }
}

/// Build the best session lock provider this machine can offer.
pub async fn session_lock() -> Arc<dyn SessionLock> {
    match LogindSessionLock::connect().await {
        Ok(lock) => Arc::new(lock),
        Err(error) => {
            tracing::debug!(%error, "systemd-logind unavailable, session lock is read-only");
            Arc::new(NullSessionLock)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_null_session_reports_unlocked_and_refuses_changes() {
        let lock = NullSessionLock;
        assert!(!lock.locked().await.unwrap());
        assert!(lock.set_locked(true).await.is_err());
        assert!(lock.subscribe().is_none());
    }
}
