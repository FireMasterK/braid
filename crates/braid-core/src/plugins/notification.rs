//! `kdeconnect.notification` — mirror phone notifications onto the desktop,
//! and desktop notifications onto the phone.
//!
//! Inline replies are the interesting part: the phone includes a
//! `requestReplyId` on a notification it can answer, and the desktop sends that
//! id back in `kdeconnect.notification.reply`. Actions work the same way with
//! `kdeconnect.notification.action`, whose wire shape is
//! `{"key": "<notification id>", "action": "<action name>"}`.
//!
//! Notification icons travel as payloads: the packet carries a `payloadHash`
//! and the payload transfer metadata, and the receiver fetches the bytes from
//! the port the sender announces.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use braid_desktop::{Action, MirroredNotification, NotificationIcon};
use braid_proto::{
    Notification, NotificationAction, NotificationActionInvoke, NotificationReply,
    NotificationRequest, Packet,
};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::plugins::mpris_art::prune_cache;
use crate::services::NotificationView;
use crate::transfer::{
    FALLBACK_PAYLOAD_PORT, PayloadRequest, PayloadServer, receive_bytes, sha256_bytes,
};

/// How long an icon payload may take.
const ICON_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an unused cached icon is kept.
const ICON_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// The largest icon payload accepted from a peer.
///
/// The transfer layer allows multi-gigabyte files; an avatar-sized icon has no
/// reason to be anywhere near that, and a lying peer should not be able to
/// fill the cache with one notification.
const MAX_ICON_SIZE: u64 = 16 * 1024 * 1024;
/// The prefix for local actions that never go to the phone.
const LOCAL_ACTION: &str = "braid:";
/// Open a URL found in the notification text.
const OPEN_LINK: &str = "braid:open:";
/// Copy a one-time code found in the notification text.
const COPY_CODE: &str = "braid:copy:";

static METADATA: PluginMetadata = PluginMetadata {
    id: "notification",
    name: "Notifications",
    description: "Mirror notifications between the phone and the desktop.",
    incoming: &[
        "kdeconnect.notification",
        "kdeconnect.notification.action",
        "kdeconnect.notification.reply",
        "kdeconnect.notification.request",
    ],
    outgoing: &[
        "kdeconnect.notification",
        "kdeconnect.notification.request",
        "kdeconnect.notification.reply",
        "kdeconnect.notification.action",
    ],
    default_enabled: true,
};

/// Notification mirroring in both directions.
#[derive(Debug, Default)]
pub struct NotificationPlugin {
    /// `(device id, peer notification id)` to the token the desktop
    /// notification surface assigned, so a cancellation can find it again.
    local_ids: Mutex<HashMap<(String, String), String>>,
    /// Notifications the phone said should only be shown once.
    seen: Mutex<HashSet<(String, String)>>,
    /// Desktop notifications currently mirrored to phones, for
    /// `kdeconnect.notification.request`.
    published: Mutex<HashMap<String, MirroredNotification>>,
}

impl NotificationPlugin {
    /// A plugin with no remembered notifications.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forward a desktop notification to a phone.
    ///
    /// The icon, when there is one, is sent as a payload after the packet.
    pub async fn publish(
        &self,
        ctx: &PluginContext,
        notification: &MirroredNotification,
    ) -> Result<()> {
        self.published.lock().await.insert(notification.id.clone(), notification.clone());

        let mut packet = Notification::new(
            notification.id.clone(),
            notification.app_name.clone(),
            notification.summary.clone(),
        );
        packet.text = Some(notification.body.clone());
        packet.ticker = Some(notification.ticker());
        packet.is_clearable = Some(notification.is_clearable);
        packet.silent = Some(notification.silent);
        packet.time = Some(notification.time.to_string());
        // The protocol's actions are bare names. The label is what the phone
        // shows and echoes back, so send that rather than an app-private key.
        let actions: Vec<NotificationAction> = notification
            .actions
            .iter()
            .filter(|action| !action.label.trim().is_empty())
            .map(|action| NotificationAction::Key(action.label.clone()))
            .collect();
        if !actions.is_empty() {
            packet.actions = Some(actions);
        }

        let Some(icon) = &notification.icon else {
            return ctx.send("kdeconnect.notification", &packet).await;
        };
        let Some(bytes) = read_icon(icon).await else {
            return ctx.send("kdeconnect.notification", &packet).await;
        };
        if bytes.is_empty() {
            return ctx.send("kdeconnect.notification", &packet).await;
        }

        let Some(certificate) = ctx.services.certificate() else {
            tracing::debug!(
                "no certificate for payload transfers; sending the notification without its icon"
            );
            return ctx.send("kdeconnect.notification", &packet).await;
        };
        let Ok(server) = PayloadServer::bind(certificate).await else {
            tracing::debug!("no payload port is free; sending the notification without its icon");
            return ctx.send("kdeconnect.notification", &packet).await;
        };
        let port = server.port();
        let hash = sha256_bytes(&bytes);
        packet.payload_hash = Some(hash);
        let mut packet = Packet::from_serializable("kdeconnect.notification", &packet)?;
        packet.set_payload(bytes.len() as u64, port);

        // Send the announcement first: the phone connects to the announced
        // port as soon as it has read the packet.
        ctx.send_packet(packet).await?;
        let size = bytes.len() as u64;
        tokio::spawn(async move {
            if let Err(error) = server.send_bytes(bytes, ICON_TIMEOUT, None).await {
                tracing::debug!(
                    error = %format!("{error:#}"),
                    size,
                    "sending a notification icon failed"
                );
            }
        });
        Ok(())
    }

    /// Tell a phone a desktop notification was withdrawn.
    pub async fn publish_cancel(&self, ctx: &PluginContext, id: &str) -> Result<()> {
        self.published.lock().await.remove(id);
        ctx.send("kdeconnect.notification", &Notification::cancel(id)).await
    }

    /// Reply to a phone notification inline.
    pub async fn reply(
        &self,
        ctx: &PluginContext,
        request_reply_id: String,
        message: String,
    ) -> Result<()> {
        ctx.send(
            "kdeconnect.notification.reply",
            &NotificationReply::new(request_reply_id, message),
        )
        .await
    }

    /// Press one of a phone notification's action buttons.
    pub async fn invoke_action(&self, ctx: &PluginContext, id: String, key: String) -> Result<()> {
        if let Some(uri) = key.strip_prefix(OPEN_LINK) {
            return ctx.services.open_uri(uri).await;
        }
        if let Some(code) = key.strip_prefix(COPY_CODE) {
            return ctx.services.clipboard.write(code).await;
        }
        ctx.send("kdeconnect.notification.action", &NotificationActionInvoke::new(id, key)).await
    }

    /// Ask a phone to withdraw one notification.
    pub async fn dismiss(&self, ctx: &PluginContext, id: String) -> Result<()> {
        ctx.send("kdeconnect.notification.request", &NotificationRequest::cancel(id)).await
    }

    /// Ask a phone to re-send every notification it holds.
    pub async fn request_all(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.notification.request", &NotificationRequest::all()).await
    }

    /// Re-send every desktop notification a phone asked about.
    async fn replay_published(&self, ctx: &PluginContext) -> Result<()> {
        let notifications: Vec<MirroredNotification> =
            self.published.lock().await.values().cloned().collect();
        for notification in notifications {
            if let Err(error) = self.publish(ctx, &notification).await {
                tracing::debug!(%error, id = %notification.id, "replaying a notification failed");
            }
        }
        Ok(())
    }

    /// Download a notification's icon, or reuse the cached copy.
    async fn download_icon(&self, ctx: &PluginContext, packet: &Packet) -> Option<PathBuf> {
        let size = packet.payload_size()?;
        if size == 0 || size > MAX_ICON_SIZE {
            tracing::debug!(size, "ignoring an implausible notification icon size");
            return None;
        }
        let port = packet.payload_port().unwrap_or(FALLBACK_PAYLOAD_PORT);

        // A hash is only a cache name; some peers omit it. Without one the
        // icon still has to be fetched, just not reused.
        let cached = packet.payload_hash().map(safe_file_name);
        let directory = ctx.config.config_dir.join("cache/notifications");
        let destination = match &cached {
            Some(name) => directory.join(name),
            None => directory.join(format!("{}-icon", crate::random::uuid_v4())),
        };
        if cached.is_some() && destination.exists() {
            return Some(destination);
        }

        let address = match ctx.peer_address().await {
            Ok(address) => address,
            Err(error) => {
                tracing::debug!(%error, "a notification icon has no peer address");
                return None;
            }
        };
        let certificate = match ctx.services.certificate() {
            Some(certificate) => certificate,
            None => {
                tracing::debug!("no certificate for payload transfers; skipping the icon");
                return None;
            }
        };
        if let Err(error) = tokio::fs::create_dir_all(&directory).await {
            tracing::debug!(%error, "creating the notification icon cache failed");
            return None;
        }

        let request = PayloadRequest {
            peer: address,
            port,
            certificate: certificate.as_ref(),
            size: Some(size),
            timeout: ICON_TIMEOUT,
        };
        match receive_bytes(request).await {
            Ok(bytes) => {
                // The peer's hash is an MD5; braid does not verify it, but
                // keeps it only as a filename.
                if let Err(error) = tokio::fs::write(&destination, &bytes).await {
                    tracing::debug!(%error, "writing a notification icon failed");
                    return None;
                }
                prune_cache(&directory, ICON_MAX_AGE).await;
                Some(destination)
            }
            Err(error) => {
                tracing::debug!(%error, "downloading a notification icon failed");
                None
            }
        }
    }

    async fn close_local(&self, ctx: &PluginContext, id: &str) {
        let device_id = ctx.device_id().await;
        let token = self.local_ids.lock().await.remove(&(device_id, id.to_string()));
        if let Some(token) = token {
            ctx.services.close_notification(&token).await;
        }
    }

    /// Take a notification braid mirrored to the desktop out of the desktop
    /// when the phone dismisses it, keeping both shades in step.
    async fn close_mirrored(&self, ctx: &PluginContext, id: &str) {
        if ctx.services.close_mirrored_notification(id).await {
            self.published.lock().await.remove(id);
        }
    }
}

#[async_trait]
impl Plugin for NotificationPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        // Ask for what the phone already has.
        self.request_all(ctx).await
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.notification.request") {
            let request: NotificationRequest =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            if request.request.unwrap_or(false) {
                self.replay_published(ctx).await?;
            }
            if let Some(id) = request.cancel {
                self.close_local(ctx, &id).await;
                self.close_mirrored(ctx, &id).await;
            }
            return Ok(());
        }

        if packet.is("kdeconnect.notification.action") {
            let invoke: NotificationActionInvoke =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            // A phone can only activate actions on notifications the desktop
            // mirrored to it. The desktop notification server gives no way to
            // re-trigger another application's action, so log it instead of
            // pretending.
            tracing::debug!(
                id = invoke.notification_id(),
                action = invoke.action_name(),
                "phone activated a desktop notification action"
            );
            return Ok(());
        }

        if packet.is("kdeconnect.notification.reply") {
            // Braid does not yet send repliable desktop notifications, so no
            // local notification can be waiting for this reply.
            tracing::debug!("ignoring a reply to a desktop notification");
            return Ok(());
        }

        let notification: Notification =
            serde_json::from_value(serde_json::Value::Object(packet.body.clone()))?;
        let device_id = ctx.device_id().await;

        if notification.is_cancellation() {
            self.close_local(ctx, &notification.id).await;
            self.close_mirrored(ctx, &notification.id).await;
            ctx.emit(ManagerEvent::NotificationClosed { device_id, id: notification.id }).await;
            return Ok(());
        }

        let key = (device_id.clone(), notification.id.clone());
        if notification.is_only_once() {
            let mut seen = self.seen.lock().await;
            if !seen.insert(key.clone()) {
                tracing::trace!(id = %notification.id, "skipping a notification already shown");
                return Ok(());
            }
            // The cache only matters across a reconnect. Bound it so a phone
            // that sends thousands of notifications cannot grow it forever.
            if seen.len() > 1024 {
                seen.clear();
                seen.insert(key.clone());
            }
        }

        let device_name = ctx.device_name().await;
        let app_name = notification
            .app_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&device_name)
            .to_string();
        let title = notification
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            // A group is a grouping hint, not usually the message's title;
            // only fall back to it when the phone sent no title at all.
            .or_else(|| {
                notification.group_name.as_deref().map(str::trim).filter(|group| !group.is_empty())
            })
            .unwrap_or(&app_name)
            .to_string();
        let body = notification.body_text();

        // Replace the previous copy of this notification instead of stacking a
        // second one; the phone sends the same id for an update.
        self.close_local(ctx, &notification.id).await;

        let icon = if packet.has_payload() { self.download_icon(ctx, &packet).await } else { None };

        let mut actions: Vec<Action> = notification
            .actions()
            .iter()
            .map(|action| Action {
                key: action.key().to_string(),
                label: action.title().to_string(),
            })
            .filter(|action| !action.label.trim().is_empty())
            .collect();
        // A link in the text is actionable even when the application offered
        // no button for it, and a one-time code can be copied the same way.
        if let Some(uri) = first_url(&format!("{title}\n{body}")) {
            actions.push(Action { key: format!("{OPEN_LINK}{uri}"), label: "Open link".into() });
        }
        if let Some(code) = one_time_code(&format!("{title}\n{body}")) {
            actions
                .push(Action { key: format!("{COPY_CODE}{code}"), label: format!("Copy {code}") });
        }

        let silent = notification.silent.unwrap_or(false);
        let view = NotificationView {
            device_id: device_id.clone(),
            remote_id: notification.id.clone(),
            app_name: app_name.clone(),
            title: title.clone(),
            body: body.clone(),
            icon,
            actions: actions.clone(),
            reply_id: notification.request_reply_id.clone(),
            silent,
            // The protocol carries no urgency, and `silent` only asks for
            // quiet: it must not demote the notification in the tray.
            urgency: 1,
            is_clearable: notification.is_clearable.unwrap_or(true),
            time: notification.time.clone(),
        };
        if let Some(token) = ctx.services.show_notification(&view).await {
            self.local_ids.lock().await.insert(key, token);
        }

        ctx.emit(ManagerEvent::Notification {
            device_id,
            app_name,
            title,
            body,
            actions: actions.into_iter().map(|action| (action.key, action.label)).collect(),
            reply_id: notification.request_reply_id.clone(),
            silent,
        })
        .await;
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        let mut ids = self.local_ids.lock().await;
        let owned: Vec<(String, String)> =
            ids.keys().filter(|(device, _)| device == &device_id).cloned().collect();
        let tokens: Vec<String> = owned.iter().filter_map(|key| ids.remove(key)).collect();
        drop(ids);
        for token in tokens {
            ctx.services.close_notification(&token).await;
        }
    }
}

/// Read an icon into the bytes a payload carries.
async fn read_icon(icon: &NotificationIcon) -> Option<Vec<u8>> {
    match icon {
        NotificationIcon::Bytes(bytes) => Some(bytes.clone()),
        NotificationIcon::File(path) => tokio::fs::read(path).await.ok(),
        NotificationIcon::Themed(name) => {
            let path = NotificationIcon::resolve(name)?.path()?.to_path_buf();
            tokio::fs::read(path).await.ok()
        }
    }
}

/// A filename that cannot escape the cache directory.
fn safe_file_name(hash: &str) -> String {
    let name = std::path::Path::new(hash)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() || name == "." || name == ".." {
        format!("{}-icon", crate::random::uuid_v4())
    } else {
        name
    }
}

/// The first `http(s)` URL in a notification, for a local "Open link" action.
fn first_url(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(index) = rest.find("http") {
        let candidate = &rest[index..];
        if !(candidate.starts_with("http://") || candidate.starts_with("https://")) {
            rest = &candidate[4..];
            continue;
        }
        let end = candidate
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '"' | '\'' | '>' | '<')
            })
            .unwrap_or(candidate.len());
        let url = candidate[..end].trim_end_matches(['.', ',', ';', ')']);
        if url.len() > "https://".len() {
            return Some(url.to_string());
        }
        rest = &candidate[4..];
    }
    None
}

/// A local action that never has to reach the phone.
pub fn is_local_action(key: &str) -> bool {
    key.starts_with(LOCAL_ACTION)
}

/// A six-digit one-time code in the notification, for a "Copy" button.
///
/// Mirrors the TOTP affordance peers offer, which lets a two-factor code be
/// used without retyping it from the mirrored notification. Only a code standing
/// on its own (`\s123456`, `123456.`, or at either end) counts, so an id inside
/// a URL or order number is not offered as a code.
fn one_time_code(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index - start == 6 {
            let before_ok = start == 0 || bytes[start - 1].is_ascii_whitespace();
            let after_ok =
                index == bytes.len() || bytes[index].is_ascii_whitespace() || bytes[index] == b'.';
            if before_ok && after_ok {
                return Some(text[start..index].to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;

    #[tokio::test]
    async fn emits_phone_notifications() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("notification").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.notification","body":{
                "id":"0|com.example|1|null|10",
                "appName":"Messages",
                "title":"Alice",
                "text":"See you at six",
                "requestReplyId":"reply-1",
                "actions":["Mark read"]
            }}"#,
        )
        .unwrap();

        NotificationPlugin::new().handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Notification { app_name, title, body, actions, reply_id, .. } => {
                assert_eq!(app_name, "Messages");
                assert_eq!(title, "Alice");
                assert_eq!(body, "See you at six");
                assert_eq!(actions, vec![("Mark read".into(), "Mark read".into())]);
                assert_eq!(reply_id.as_deref(), Some("reply-1"));
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn conversation_replaces_the_body_and_the_title_wins_over_the_group() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("notification-conversation").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.notification","body":{
                "id":"group-1",
                "appName":"Signal",
                "title":"Weekend",
                "text":"See you at six",
                "groupName":"Signal",
                "conversation":[
                    {"sender":"Alice","content":"Hi"},
                    {"sender":"Bob","content":"See you at six"}
                ]
            }}"#,
        )
        .unwrap();

        NotificationPlugin::new().handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Notification { title, body, .. } => {
                assert_eq!(title, "Weekend");
                assert_eq!(body, "Alice: Hi\nBob: See you at six");
            }
            other => panic!("unexpected event {other:?}"),
        }

        // With no title the group name is all there is to show.
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.notification","body":{
                "id":"group-2","appName":"Signal","text":"Hi","groupName":"Work"
            }}"#,
        )
        .unwrap();
        NotificationPlugin::new().handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Notification { title, .. } => assert_eq!(title, "Work"),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn only_once_notifications_are_not_shown_twice() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("notification-only-once").await;
        let raw = br#"{"id":1,"type":"kdeconnect.notification","body":{
            "id":"once-1","appName":"Signal","title":"Alice","text":"Hi",
            "silent":true,"onlyOnce":true
        }}"#;
        let plugin = NotificationPlugin::new();
        plugin.handle(&ctx, Packet::parse(raw).unwrap()).await.unwrap();
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::Notification { .. }));
        plugin.handle(&ctx, Packet::parse(raw).unwrap()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.recv()).await.is_err(),
            "a replayed notification must not be shown again"
        );
    }

    #[tokio::test]
    async fn cancellations_emit_closed_events() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("notification-cancel").await;
        let mut packet = Packet::new("kdeconnect.notification");
        packet.set("id", serde_json::json!("42"));
        packet.set("isCancel", serde_json::json!(true));
        NotificationPlugin::new().handle(&ctx, packet).await.unwrap();
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::NotificationClosed { .. }));
    }

    #[tokio::test]
    async fn replies_and_actions_go_to_the_peer() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("notification-reply").await;
        let plugin = NotificationPlugin::new();

        plugin.reply(&ctx, "reply-1".into(), "on my way".into()).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.notification.reply");
        assert_eq!(packet.get_str("requestReplyId"), Some("reply-1"));
        assert_eq!(packet.get_str("message"), Some("on my way"));

        plugin.invoke_action(&ctx, "42".into(), "Mark read".into()).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.notification.action");
        assert_eq!(packet.get_str("key"), Some("42"));
        assert_eq!(packet.get_str("action"), Some("Mark read"));

        plugin.dismiss(&ctx, "42".into()).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.notification.request");
        assert_eq!(packet.get_str("cancel"), Some("42"));
    }

    #[tokio::test]
    async fn publishing_maps_the_desktop_shape() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("notification-publish").await;
        let notification = MirroredNotification {
            app_name: "Spotify".into(),
            id: "spotify-1".into(),
            summary: "Now playing".into(),
            body: "A song".into(),
            actions: vec![Action { key: "next".into(), label: "Next".into() }],
            is_clearable: true,
            time: 1_700_000_000_000,
            ..MirroredNotification::default()
        };
        NotificationPlugin::new().publish(&ctx, &notification).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.notification");
        assert_eq!(packet.get_str("id"), Some("spotify-1"));
        assert_eq!(packet.get_str("appName"), Some("Spotify"));
        assert_eq!(packet.get_str("title"), Some("Now playing"));
        assert_eq!(packet.get_str("ticker"), Some("Now playing: A song"));
        assert_eq!(packet.get_str("time"), Some("1700000000000"));
        assert_eq!(
            packet.get("actions"),
            Some(&serde_json::json!(["Next"])),
            "the protocol's action list is bare names"
        );
    }

    #[tokio::test]
    async fn publishing_with_an_icon_announces_a_payload() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("notification-publish-icon").await;
        let notification = MirroredNotification {
            app_name: "Signal".into(),
            id: "signal-1".into(),
            summary: "Alice".into(),
            body: "Hi".into(),
            icon: Some(NotificationIcon::Bytes(vec![0x89, b'P', b'N', b'G'])),
            ..MirroredNotification::default()
        };
        NotificationPlugin::new().publish(&ctx, &notification).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.notification");
        assert_eq!(packet.payload_size(), Some(4));
        assert!(packet.payload_port().is_some());
        assert!(packet.get_str("payloadHash").is_some());
    }

    #[tokio::test]
    async fn downloads_and_caches_a_notification_icon() {
        let (ctx, device, _packets, events) =
            crate::plugin::testing::context("notification-icon-download").await;
        // Only the address matters; the payload port comes from the packet.
        device.set_address(Some("127.0.0.1:1".parse().unwrap())).await;

        // Unique bytes keep a previous run's cached icon from satisfying the
        // request without a transfer.
        let mut bytes = vec![0x89, b'P', b'N', b'G'];
        bytes.extend_from_slice(crate::random::uuid_v4().as_bytes());
        let hash = sha256_bytes(&bytes);
        let certificate = ctx.services.certificate().expect("the test device has a certificate");
        let server = PayloadServer::bind(certificate).await.unwrap();
        let port = server.port();
        let expected = bytes.clone();
        let sending =
            tokio::spawn(
                async move { server.send_bytes(bytes, Duration::from_secs(5), None).await },
            );

        let raw = format!(
            r#"{{"id":1,"type":"kdeconnect.notification","body":{{
                "id":"icon-1","appName":"Signal","title":"Alice","text":"Hi",
                "payloadHash":"{hash}",
                "payloadSize":{},
                "payloadTransferInfo":{{"port":{port}}}
            }}}}"#,
            expected.len()
        );
        NotificationPlugin::new()
            .handle(&ctx, Packet::parse(raw.as_bytes()).unwrap())
            .await
            .unwrap();

        let cached = ctx.config.config_dir.join("cache/notifications").join(&hash);
        assert_eq!(tokio::fs::read(&cached).await.unwrap(), expected);
        sending.await.unwrap().unwrap();
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::Notification { .. }));
    }

    #[tokio::test]
    async fn requests_replay_published_notifications() {
        let (ctx, _device, packets, _events) =
            crate::plugin::testing::context("notification-request").await;
        let plugin = NotificationPlugin::new();
        let notification = MirroredNotification {
            app_name: "Spotify".into(),
            id: "spotify-1".into(),
            summary: "Now playing".into(),
            body: "A song".into(),
            ..MirroredNotification::default()
        };
        plugin.publish(&ctx, &notification).await.unwrap();
        packets.recv().await.unwrap();

        let mut request = Packet::new("kdeconnect.notification.request");
        request.set("request", serde_json::json!(true));
        plugin.handle(&ctx, request).await.unwrap();
        let replayed = packets.recv().await.unwrap();
        assert_eq!(replayed.packet_type, "kdeconnect.notification");
        assert_eq!(replayed.get_str("id"), Some("spotify-1"));
    }

    #[test]
    fn finds_a_url_in_notification_text() {
        assert_eq!(
            first_url("Look at https://example.com/a?b=1, then reply"),
            Some("https://example.com/a?b=1".into())
        );
        assert_eq!(first_url("nothing here"), None);
        assert_eq!(first_url("ftp://example.com"), None);
    }

    #[test]
    fn finds_a_six_digit_code_only_when_it_stands_alone() {
        assert_eq!(one_time_code("Your code is 123456."), Some("123456".into()));
        assert_eq!(one_time_code("123456"), Some("123456".into()));
        assert_eq!(one_time_code("call 1234567890"), None);
        assert_eq!(one_time_code("id A123456B"), None);
        assert_eq!(one_time_code("12345 or 1234567"), None);
    }

    #[test]
    fn only_standalone_six_digit_codes_are_offered() {
        assert_eq!(one_time_code("Your code is 123456"), Some("123456".to_owned()));
        assert_eq!(one_time_code("123456."), Some("123456".to_owned()));
        assert_eq!(one_time_code("https://example.test/123456"), None);
        assert_eq!(one_time_code("order 1234567"), None);
        assert_eq!(one_time_code("abc123456def"), None);
    }

    #[tokio::test]
    async fn text_links_and_codes_become_local_actions() {
        #[derive(Debug, Default)]
        struct RecordingClipboard(std::sync::Mutex<String>);

        #[async_trait]
        impl crate::services::ClipboardBridge for RecordingClipboard {
            async fn read(&self) -> Result<Option<String>> {
                Ok(Some(self.0.lock().unwrap().clone()))
            }

            async fn write(&self, text: &str) -> Result<()> {
                *self.0.lock().unwrap() = text.to_owned();
                Ok(())
            }
        }

        let clipboard = Arc::new(RecordingClipboard::default());
        let services = crate::services::DesktopServices::null(
            std::env::temp_dir().join("braid-plugin-notification-actions"),
        )
        .await
        .unwrap()
        .with_clipboard(clipboard.clone());
        let (ctx, _device, packets, events) =
            crate::plugin::testing::context_with_services("notification-actions", services).await;

        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.notification","body":{
                "id":"build-1",
                "appName":"CI",
                "title":"Build failed",
                "text":"See https://ci.example/log/1 and use code 123456"
            }}"#,
        )
        .unwrap();
        let plugin = NotificationPlugin::new();
        plugin.handle(&ctx, packet).await.unwrap();

        let actions = match events.recv().await.unwrap() {
            ManagerEvent::Notification { actions, .. } => actions,
            other => panic!("unexpected event {other:?}"),
        };
        assert!(
            actions.contains(&("braid:open:https://ci.example/log/1".into(), "Open link".into()))
        );
        assert!(actions.contains(&("braid:copy:123456".into(), "Copy 123456".into())));

        plugin.invoke_action(&ctx, "build-1".into(), "braid:copy:123456".into()).await.unwrap();
        assert_eq!(*clipboard.0.lock().unwrap(), "123456");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), packets.recv()).await.is_err(),
            "a local action must not reach the phone"
        );
    }

    #[tokio::test]
    async fn silent_notifications_suppress_sound() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("notification-silent").await;
        let packet = Packet::parse(
            br#"{"id":1,"type":"kdeconnect.notification","body":{
                "id":"quiet-1","appName":"Signal","title":"Alice","text":"Hi","silent":true
            }}"#,
        )
        .unwrap();

        NotificationPlugin::new().handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Notification { silent, .. } => assert!(silent),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn icon_cache_names_cannot_escape() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert!(!safe_file_name("..").contains(".."));
    }
}
