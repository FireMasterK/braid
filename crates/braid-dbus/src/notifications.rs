//! The desktop notification surface braid shows phone notifications on.
//!
//! When the GNOME Shell extension is running its message tray is used through
//! `dev.braid.Shell1`, because it can carry inline-reply widgets and tells the
//! daemon when the user dismisses a notification. Otherwise the standard
//! `org.freedesktop.Notifications` interface is used, and its `ActionInvoked`
//! and `NotificationClosed` signals are routed back to the phone.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use async_trait::async_trait;
use braid_core::{NotificationBridge, NotificationView};
use braid_desktop::{DisplayNotification, NotificationSender};
use crossfire::{MAsyncRx, MAsyncTx, mpmc};
use futures::StreamExt;
use tokio::sync::Mutex as AsyncMutex;
use zbus::Connection;
use zbus::OwnedVariant;
use zbus::proxy::CacheProperties;

use crate::proxy::ShellProxy;
use crate::types;

/// A user interaction with a phone notification shown on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationCall {
    /// One of the notification's actions was pressed.
    Action {
        /// The device that owns the notification.
        device_id: String,
        /// The phone's notification id.
        remote_id: String,
        /// The action name the phone expects.
        action: String,
    },
    /// The user dismissed the notification.
    Dismiss {
        /// The device that owns the notification.
        device_id: String,
        /// The phone's notification id.
        remote_id: String,
    },
}

/// Watch the desktop's notification server for buttons pressed on braid's own
/// notifications.
///
/// This is separate from the mirroring path: call notifications are raised by
/// the daemon directly, so their `ActionInvoked` signals are not tied to a
/// phone notification id. The receiver yields `(server id, action key)`, and
/// the caller maps the id back to the device whose call it belongs to.
///
/// The task stops when the server disappears; a missing server is not an error
/// because braid still works without notifications.
pub async fn watch_call_actions(
    connection: Connection,
) -> Result<tokio::sync::mpsc::UnboundedReceiver<(u32, String)>> {
    let proxy = FreedesktopNotificationsProxy::builder(&connection)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .context("watching notification actions")?;
    let mut signals = proxy.receive_action_invoked().await.context("subscribing to actions")?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(signal) = signals.next().await {
            let Ok(args) = signal.args() else {
                continue;
            };
            if tx.send((*args.id(), args.action().to_string())).is_err() {
                return;
            }
        }
    });
    Ok(rx)
}

/// `org.freedesktop.Notifications`, just enough to receive its signals.
#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait FreedesktopNotifications {
    /// A notification action was activated.
    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action: &str) -> zbus::Result<()>;
    /// A notification was dismissed, expired or closed.
    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

/// What a mirrored notification was, so a later signal can route it.
#[derive(Debug, Clone)]
struct Pending {
    device_id: String,
    remote_id: String,
    is_clearable: bool,
}

/// The notification bridge installed in [`braid_core::DesktopServices`].
#[derive(Debug)]
pub struct DesktopNotifications {
    connection: Connection,
    shell_present: Arc<AtomicBool>,
    sender: Option<NotificationSender>,
    pending: Arc<AsyncMutex<HashMap<u32, Pending>>>,
    closing: Arc<AsyncMutex<Vec<u32>>>,
    calls: AsyncMutex<Option<MAsyncRx<mpmc::Array<NotificationCall>>>>,
    calls_tx: MAsyncTx<mpmc::Array<NotificationCall>>,
}

impl DesktopNotifications {
    /// Build the bridge.
    ///
    /// `shell_present` is the daemon's live view of whether
    /// `dev.braid.Shell` is owned, so the extension may start after us.
    pub async fn new(connection: Connection, shell_present: Arc<AtomicBool>) -> Result<Self> {
        let sender = match NotificationSender::connect().await {
            Ok(sender) => Some(sender),
            Err(error) => {
                tracing::debug!(%error, "no freedesktop notification server is available");
                None
            }
        };
        let (calls_tx, calls) = mpmc::bounded_async(64);
        let bridge = Self {
            connection,
            shell_present,
            sender,
            pending: Arc::new(AsyncMutex::new(HashMap::new())),
            closing: Arc::new(AsyncMutex::new(Vec::new())),
            calls: AsyncMutex::new(Some(calls)),
            calls_tx,
        };
        bridge.watch_signals();
        Ok(bridge)
    }

    /// The next user interaction with a mirrored notification.
    ///
    /// Returns `None` once the bridge is gone.
    pub async fn next_call(&self) -> Option<NotificationCall> {
        let mut calls = self.calls.lock().await;
        calls.as_mut()?.recv().await.ok()
    }

    /// Build the `a{sv}` dictionary the Shell extension's `ShowNotification`
    /// takes.
    pub fn dictionary(notification: &NotificationView) -> HashMap<String, OwnedVariant> {
        let mut dictionary = HashMap::new();
        dictionary.insert("device".into(), types::text(&notification.device_id));
        dictionary.insert("app".into(), types::text(&notification.app_name));
        dictionary.insert("title".into(), types::text(&notification.title));
        dictionary.insert("body".into(), types::text(&notification.body));
        dictionary.insert("remoteId".into(), types::text(&notification.remote_id));
        dictionary.insert("silent".into(), types::owned(notification.silent));
        dictionary.insert("clearable".into(), types::owned(notification.is_clearable));
        dictionary.insert("urgency".into(), types::owned(notification.urgency));
        if let Some(reply_id) = notification.reply_id.as_deref() {
            dictionary.insert("replyId".into(), types::text(reply_id));
        }
        if let Some(icon) = notification.icon.as_ref() {
            dictionary.insert("icon".into(), types::text(&icon.to_string_lossy()));
        }
        if let Some(time) = notification.time.as_deref() {
            dictionary.insert("time".into(), types::text(time));
        }
        let actions: Vec<String> = notification
            .actions
            .iter()
            .flat_map(|action| [action.key.clone(), action.label.clone()])
            .collect();
        dictionary.insert("actions".into(), types::owned(actions));
        dictionary
    }

    async fn shell(&self) -> Result<ShellProxy<'static>> {
        ShellProxy::builder(&self.connection)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("building a dev.braid.Shell1 proxy")
    }

    /// Watch the freedesktop server's signals, if it has any.
    fn watch_signals(&self) {
        if self.sender.is_none() {
            return;
        }
        let pending = self.pending.clone();
        let closing = self.closing.clone();
        let calls = self.calls_tx.clone();
        let connection = self.connection.clone();
        tokio::spawn(async move {
            let proxy = match FreedesktopNotificationsProxy::builder(&connection)
                .cache_properties(CacheProperties::No)
                .build()
                .await
            {
                Ok(proxy) => proxy,
                Err(error) => {
                    tracing::debug!(%error, "watching notification signals failed");
                    return;
                }
            };
            let actions = proxy.receive_action_invoked().await;
            let closed = proxy.receive_notification_closed().await;
            let (Ok(mut actions), Ok(mut closed)) = (actions, closed) else {
                tracing::debug!("the notification server has no signal interfaces");
                return;
            };
            loop {
                tokio::select! {
                    Some(signal) = actions.next() => {
                        let Ok(args) = signal.args() else { continue };
                        let id = *args.id();
                        let action = args.action().to_string();
                        let Some(pending) = pending.lock().await.get(&id).cloned() else {
                            continue;
                        };
                        let _ = calls.send(NotificationCall::Action {
                            device_id: pending.device_id,
                            remote_id: pending.remote_id,
                            action,
                        }).await;
                    }
                    Some(signal) = closed.next() => {
                        let Ok(args) = signal.args() else { continue };
                        let id = *args.id();
                        let reason = *args.reason();
                        let Some(pending) = pending.lock().await.remove(&id) else {
                            continue;
                        };
                        // 1 = expired, 2 = dismissed by the user,
                        // 3 = CloseNotification, 4 = undefined.
                        let dismissed_by_user = reason == 2;
                        let we_closed_it = {
                            let mut closing = closing.lock().await;
                            match closing.iter().position(|candidate| *candidate == id) {
                                Some(index) => {
                                    closing.remove(index);
                                    true
                                }
                                None => false,
                            }
                        };
                        if dismissed_by_user && pending.is_clearable && !we_closed_it {
                            let _ = calls.send(NotificationCall::Dismiss {
                                device_id: pending.device_id,
                                remote_id: pending.remote_id,
                            }).await;
                        }
                    }
                    else => return,
                }
            }
        });
    }
}

#[async_trait]
impl NotificationBridge for DesktopNotifications {
    async fn show(&self, notification: &NotificationView) -> Result<String> {
        if self.shell_present.load(Ordering::Relaxed) {
            match self.shell().await {
                Ok(shell) => match shell.show_notification(Self::dictionary(notification)).await {
                    Ok(token) => return Ok(format!("shell:{token}")),
                    Err(error) => {
                        // The extension may have stopped between the flag
                        // check and the call; fall through to freedesktop.
                        tracing::debug!(%error, "the Shell notification failed");
                    }
                },
                Err(error) => tracing::debug!(%error, "the Shell proxy is unavailable"),
            }
        }

        let Some(sender) = self.sender.as_ref() else {
            anyhow::bail!("no notification server is available");
        };
        // The freedesktop interface has no inline reply widget; the Shell path
        // is the only one that can answer a repliable notification.
        let display = DisplayNotification {
            app_name: notification.app_name.clone(),
            summary: notification.title.clone(),
            body: notification.body.clone(),
            icon: notification.icon.clone().map(braid_desktop::NotificationIcon::File),
            actions: notification.actions.clone(),
            silent: notification.silent,
            sound_name: (!notification.silent)
                .then(|| braid_desktop::DEFAULT_NOTIFICATION_SOUND.to_owned()),
            sound_file: None,
            urgency: notification.urgency,
            category: None,
        };
        let id = sender.show(&display).await.context("showing a notification")?;
        if id == 0 {
            anyhow::bail!("the notification server declined the notification");
        }
        self.pending.lock().await.insert(
            id,
            Pending {
                device_id: notification.device_id.clone(),
                remote_id: notification.remote_id.clone(),
                is_clearable: notification.is_clearable,
            },
        );
        Ok(format!("fdo:{id}"))
    }

    async fn close(&self, token: &str) -> Result<()> {
        if let Some(token) = token.strip_prefix("shell:") {
            let shell = self.shell().await?;
            return shell.withdraw_notification(token).await.context("withdrawing a notification");
        }
        if let Some(id) = token.strip_prefix("fdo:") {
            let id: u32 = id.parse().context("a freedesktop notification id")?;
            self.pending.lock().await.remove(&id);
            // Mark it so the resulting NotificationClosed signal does not look
            // like the user dismissing the notification.
            let mut closing = self.closing.lock().await;
            closing.push(id);
            // Some servers never emit NotificationClosed for a withdrawal;
            // keep the marker from growing forever.
            if closing.len() > 64 {
                closing.remove(0);
            }
            drop(closing);
            if let Some(sender) = self.sender.as_ref() {
                sender.close(id).await?;
            }
        }
        Ok(())
    }
}
