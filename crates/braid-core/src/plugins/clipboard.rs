//! `kdeconnect.clipboard` — keep the two clipboards in sync.
//!
//! Updates carry a millisecond timestamp; the receiver discards anything older
//! than the last update it applied, which stops a slow link from resurrecting
//! stale text. `kdeconnect.clipboard.connect` is the same body sent once right
//! after connecting so both sides start from the same content.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use braid_proto::{Clipboard, ClipboardFile, Packet};
use tokio::sync::Mutex;

use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::services::{
    CLIPBOARD_CACHE_ENTRIES, ClipboardContent, DesktopServices, prune_clipboard_dir,
};
use crate::transfer::{accept_file, offer_file, sha256_file, unique_path};

/// How long a clipboard file transfer may take end to end.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Extensions treated as an image when a peer sends a clipboard file.
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp"];

static METADATA: PluginMetadata = PluginMetadata {
    id: "clipboard",
    name: "Clipboard",
    description: "Share copied text, images and files with connected devices.",
    incoming: &[
        "kdeconnect.clipboard",
        "kdeconnect.clipboard.connect",
        "kdeconnect.clipboard.file",
    ],
    outgoing: &[
        "kdeconnect.clipboard",
        "kdeconnect.clipboard.connect",
        "kdeconnect.clipboard.file",
    ],
    default_enabled: true,
};

/// What was last sent to a device, so a poll cannot echo it straight back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fingerprint {
    /// The text itself.
    Text(String),
    /// SHA-256 of a file or image.
    File(String),
}

/// Clipboard synchronisation.
#[derive(Debug)]
pub struct ClipboardPlugin {
    /// Newest timestamp applied per device.
    last_incoming: Mutex<HashMap<String, i64>>,
    /// The content last sent per device, so a poll cannot echo it straight back.
    ///
    /// Shared rather than owned because a received file is hashed and recorded
    /// from the task that writes the payload, which outlives this call.
    last_sent: Arc<Mutex<HashMap<String, Fingerprint>>>,
}

/// Largest file the policy allows, in bytes.
fn max_file_bytes(policy: &crate::config::ClipboardConfig) -> u64 {
    u64::from(policy.max_file_size_mb).saturating_mul(1024 * 1024)
}

/// Whether `path` is a file the Shell extension exported on our behalf.
fn is_temporary(services: &DesktopServices, path: &Path) -> bool {
    path.starts_with(&services.clipboard_outbox)
}

/// Remove an exported clipboard file that will not be sent.
async fn discard_temporary(temporary: bool, path: &Path) {
    if !temporary {
        return;
    }
    if let Err(error) = tokio::fs::remove_file(path).await {
        tracing::debug!(%error, path = %path.display(), "removing an exported clipboard file failed");
    }
}

/// Whether `path`'s extension names an image format.
fn is_image_path(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| {
        IMAGE_EXTENSIONS.iter().any(|known| known.eq_ignore_ascii_case(extension))
    })
}

impl Default for ClipboardPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardPlugin {
    /// A new plugin with no remembered state.
    pub fn new() -> Self {
        Self {
            last_incoming: Mutex::new(HashMap::new()),
            last_sent: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Push a local clipboard change to every connected device.
    pub async fn publish(
        &self,
        services: &DesktopServices,
        contexts: &[PluginContext],
        content: ClipboardContent,
    ) {
        match content {
            ClipboardContent::Text(text) => self.publish_text(contexts, text).await,
            ClipboardContent::Image { path } => self.publish_file(services, contexts, path).await,
            ClipboardContent::File { path } => self.publish_file(services, contexts, path).await,
        }
    }

    /// Push a text change.
    async fn publish_text(&self, contexts: &[PluginContext], text: String) {
        if text.is_empty() {
            return;
        }
        for ctx in contexts {
            if !ctx.device.is_connected().await || !ctx.peer_supports("kdeconnect.clipboard").await
            {
                continue;
            }
            let device_id = ctx.device_id().await;
            {
                let sent = self.last_sent.lock().await;
                if sent.get(&device_id) == Some(&Fingerprint::Text(text.clone())) {
                    continue;
                }
            }
            match ctx.send("kdeconnect.clipboard", &Clipboard::stamped(&text)).await {
                // Remembered only once it is actually on the wire: a send that
                // failed (a channel closing under us) must still be retried by
                // the next change instead of reading as already delivered.
                Ok(()) => {
                    self.last_sent.lock().await.insert(device_id, Fingerprint::Text(text.clone()));
                }
                Err(error) => {
                    tracing::debug!(%error, "sending a clipboard update failed");
                }
            }
        }
    }

    /// Push a copied image or file as a payload.
    ///
    /// Peers that do not advertise `kdeconnect.clipboard.file` cannot receive
    /// it, so unlike text there is no fallback: the content is simply skipped.
    async fn publish_file(
        &self,
        services: &DesktopServices,
        contexts: &[PluginContext],
        path: std::path::PathBuf,
    ) {
        let policy = services.clipboard_config();
        let temporary = is_temporary(services, &path);
        if !policy.share_files {
            discard_temporary(temporary, &path).await;
            return;
        }
        if contexts.is_empty() && !temporary {
            return;
        }

        let max_bytes = max_file_bytes(&policy);
        let metadata = match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                tracing::debug!(path = %path.display(), "clipboard content is not a regular file");
                discard_temporary(temporary, &path).await;
                return;
            }
            Err(error) => {
                tracing::debug!(%error, path = %path.display(), "reading clipboard content failed");
                discard_temporary(temporary, &path).await;
                return;
            }
        };
        if metadata.len() > max_bytes {
            tracing::debug!(
                path = %path.display(),
                bytes = metadata.len(),
                limit = max_bytes,
                "clipboard file is larger than the configured limit"
            );
            discard_temporary(temporary, &path).await;
            return;
        }

        let hash = match sha256_file(&path).await {
            Ok(hash) => hash,
            Err(error) => {
                tracing::debug!(%error, path = %path.display(), "hashing clipboard content failed");
                discard_temporary(temporary, &path).await;
                return;
            }
        };
        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "braid-clipboard".to_string());
        let body = ClipboardFile::new(filename);
        let mut transfers = Vec::new();

        for ctx in contexts {
            if !ctx.device.is_connected().await
                || !ctx.peer_supports("kdeconnect.clipboard.file").await
            {
                continue;
            }
            let device_id = ctx.device_id().await;
            {
                let sent = self.last_sent.lock().await;
                if sent.get(&device_id) == Some(&Fingerprint::File(hash.clone())) {
                    continue;
                }
            }
            let packet = match Packet::from_serializable("kdeconnect.clipboard.file", &body) {
                Ok(packet) => packet,
                Err(error) => {
                    tracing::debug!(%error, "building a clipboard file packet failed");
                    return;
                }
            };
            match offer_file(ctx, packet, path.clone(), TRANSFER_TIMEOUT, None).await {
                Ok(transfer) => {
                    self.last_sent.lock().await.insert(device_id, Fingerprint::File(hash.clone()));
                    transfers.push(transfer);
                }
                Err(error) => {
                    tracing::debug!(%error, path = %path.display(), "sending a clipboard file failed");
                }
            }
        }

        // The extension copies an outgoing image into the runtime outbox; it
        // must stay until every payload server has read it.
        if temporary {
            let path = path.clone();
            tokio::spawn(async move {
                for transfer in transfers {
                    let _ = transfer.await;
                }
                if let Err(error) = tokio::fs::remove_file(&path).await {
                    tracing::debug!(%error, path = %path.display(), "removing an exported clipboard file failed");
                }
            });
        }
    }

    /// Send the current clipboard as an opening sync.
    async fn sync_on_connect(&self, ctx: &PluginContext) -> Result<()> {
        self.push(ctx, "kdeconnect.clipboard.connect", None).await
    }

    /// Send the current clipboard, skipping text the peer already sent.
    async fn push(&self, ctx: &PluginContext, packet_type: &str, skip: Option<&str>) -> Result<()> {
        let Some(text) = ctx.services.clipboard.read().await? else {
            return Ok(());
        };
        if text.is_empty() || skip == Some(text.as_str()) {
            return Ok(());
        }
        let device_id = ctx.device_id().await;
        ctx.send(packet_type, &Clipboard::stamped(text.clone())).await?;
        self.last_sent.lock().await.insert(device_id, Fingerprint::Text(text));
        Ok(())
    }

    /// Receive a copied image or file into the clipboard cache.
    async fn handle_file(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        let policy = ctx.services.clipboard_config();
        if !policy.receive || !policy.share_files {
            return Ok(());
        }

        let file: ClipboardFile =
            serde_json::from_value(serde_json::Value::Object(packet.body.clone()))?;
        let filename = file.safe_filename().context("the clipboard file had no usable name")?;
        let max_bytes = max_file_bytes(&policy);
        if let Some(size) = packet.payload_size()
            && size > max_bytes
        {
            bail!("the clipboard file is larger than the {max_bytes} byte limit");
        }
        if packet.payload_size().is_none() && packet.payload_transfer_info().is_none() {
            bail!("the clipboard file announced no payload");
        }

        tokio::fs::create_dir_all(&ctx.services.clipboard_cache).await?;
        let destination = unique_path(&ctx.services.clipboard_cache, &filename);
        let is_image = is_image_path(&destination);
        let device_id = ctx.device_id().await;
        let last_sent = self.last_sent.clone();
        let ctx = ctx.clone();
        let packet = packet.clone();

        tokio::spawn(async move {
            match accept_file(&ctx, &packet, destination.clone(), None, TRANSFER_TIMEOUT, None)
                .await
            {
                Ok(stats) => {
                    // A peer that announced no size streams until it closes;
                    // enforce the policy limit once the real size is known.
                    if stats.bytes > max_bytes {
                        tokio::fs::remove_file(&destination).await.ok();
                        tracing::debug!(
                            bytes = stats.bytes,
                            limit = max_bytes,
                            "discarding an oversized clipboard file"
                        );
                        return;
                    }
                    match ctx.services.clipboard.write_file(&destination, is_image).await {
                        Ok(()) => {
                            // The file is on the clipboard now, so a later
                            // local read that sees it must not offer it back
                            // to the sender.
                            match sha256_file(&destination).await {
                                Ok(hash) => {
                                    last_sent
                                        .lock()
                                        .await
                                        .insert(device_id, Fingerprint::File(hash));
                                }
                                Err(error) => {
                                    tracing::debug!(
                                        %error,
                                        "hashing a received clipboard file failed"
                                    );
                                }
                            }
                        }
                        Err(error) => {
                            tracing::debug!(%error, "writing a clipboard file failed");
                        }
                    }
                    prune_clipboard_dir(&ctx.services.clipboard_cache, CLIPBOARD_CACHE_ENTRIES)
                        .await;
                    tracing::debug!(bytes = stats.bytes, "clipboard file received");
                }
                Err(error) => {
                    tracing::debug!(%error, "receiving a clipboard file failed");
                }
            }
        });

        Ok(())
    }
}

#[async_trait]
impl Plugin for ClipboardPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn on_connected(&self, ctx: &PluginContext) -> Result<()> {
        let policy = ctx.services.clipboard_config();
        if !policy.send || !policy.sync_on_connect {
            return Ok(());
        }
        if ctx.peer_supports("kdeconnect.clipboard.connect").await
            && let Err(error) = self.sync_on_connect(ctx).await
        {
            tracing::debug!(%error, "clipboard sync on connect failed");
        }
        Ok(())
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.clipboard.file") {
            return self.handle_file(ctx, packet).await;
        }

        let clipboard: Clipboard =
            serde_json::from_value(serde_json::Value::Object(packet.body.clone()))?;
        let policy = ctx.services.clipboard_config();
        let is_connect = packet.is("kdeconnect.clipboard.connect");

        // Receiving is off: the phone's text is dropped, but the opening
        // exchange still carries ours when sharing that direction is allowed.
        if !policy.receive {
            if is_connect && policy.send && policy.sync_on_connect {
                self.push(ctx, "kdeconnect.clipboard", Some(&clipboard.content)).await?;
            }
            return Ok(());
        }

        let device_id = ctx.device_id().await;
        let incoming = clipboard.timestamp.unwrap_or(0);

        {
            let mut timestamps = self.last_incoming.lock().await;
            let recorded = timestamps.entry(device_id.clone()).or_insert(0);
            if incoming != 0 && incoming <= *recorded {
                tracing::trace!(device = %device_id, "ignoring a stale clipboard update");
                return Ok(());
            }
            if incoming != 0 {
                *recorded = incoming;
            }
        }

        if !clipboard.content.is_empty() {
            self.last_sent
                .lock()
                .await
                .insert(device_id.clone(), Fingerprint::Text(clipboard.content.clone()));
            if let Err(error) = ctx.services.clipboard.write(&clipboard.content).await {
                tracing::debug!(%error, "writing the clipboard failed");
            }
        }

        if is_connect && policy.send && policy.sync_on_connect {
            self.push(ctx, "kdeconnect.clipboard", Some(&clipboard.content)).await?;
        }
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        let device_id = ctx.device_id().await;
        self.last_incoming.lock().await.remove(&device_id);
        self.last_sent.lock().await.remove(&device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ClipboardConfig;
    use crate::plugin::testing;
    use crate::services::DesktopServices;
    use async_trait::async_trait;
    use braid_proto::{DeviceType, Identity};
    use std::sync::Arc;

    /// A clipboard that remembers what it started with and what was written.
    #[derive(Debug, Default)]
    struct FakeClipboard {
        initial: std::sync::Mutex<Option<String>>,
        written: std::sync::Mutex<Vec<String>>,
    }

    impl FakeClipboard {
        fn new(initial: Option<&str>) -> Self {
            Self {
                initial: std::sync::Mutex::new(initial.map(str::to_owned)),
                written: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl crate::services::ClipboardBridge for FakeClipboard {
        async fn read(&self) -> Result<Option<String>> {
            Ok(self.initial.lock().unwrap().clone())
        }

        async fn write(&self, text: &str) -> Result<()> {
            self.written.lock().unwrap().push(text.to_owned());
            Ok(())
        }
    }

    async fn services_with(
        name: &str,
        clipboard: Arc<FakeClipboard>,
        policy: ClipboardConfig,
    ) -> DesktopServices {
        DesktopServices::null(std::env::temp_dir().join(format!("braid-clipboard-{name}")))
            .await
            .expect("in-memory desktop services")
            .with_clipboard(clipboard)
            .with_clipboard_config(policy)
    }

    async fn advertise(device: &std::sync::Arc<crate::device::RemoteDevice>) {
        device
            .set_identity(Identity::new(
                "0123456789abcdef0123456789abcdef",
                "test-phone",
                DeviceType::new("phone"),
                vec!["kdeconnect.clipboard".into(), "kdeconnect.clipboard.connect".into()],
                vec!["kdeconnect.clipboard".into()],
            ))
            .await;
    }

    /// Advertise the image and file capability as well.
    async fn advertise_files(device: &std::sync::Arc<crate::device::RemoteDevice>) {
        device
            .set_identity(Identity::new(
                "0123456789abcdef0123456789abcdef",
                "test-phone",
                DeviceType::new("phone"),
                vec![
                    "kdeconnect.clipboard".into(),
                    "kdeconnect.clipboard.connect".into(),
                    "kdeconnect.clipboard.file".into(),
                ],
                vec!["kdeconnect.clipboard".into()],
            ))
            .await;
    }

    /// Publish text through the plugin the way the daemon does.
    async fn publish_text(plugin: &ClipboardPlugin, ctx: &PluginContext, text: &str) {
        plugin
            .publish(&ctx.services, std::slice::from_ref(ctx), ClipboardContent::Text(text.into()))
            .await;
    }

    /// A temporary file with `contents`, removed by the caller.
    async fn temporary_file(name: &str, contents: &[u8]) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!("braid-clipboard-{name}"));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let path = directory.join(name);
        tokio::fs::write(&path, contents).await.unwrap();
        path
    }

    #[tokio::test]
    async fn publishes_once_per_change() {
        let (ctx, device, packets, _events) = testing::context("clipboard-publish").await;
        advertise(&device).await;
        let plugin = ClipboardPlugin::new();

        publish_text(&plugin, &ctx, "hello").await;
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.clipboard");
        assert_eq!(packet.get_str("content"), Some("hello"));
        assert!(packet.get_i64("timestamp").is_some());

        // The same text is not sent twice.
        publish_text(&plugin, &ctx, "hello").await;
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn skips_peers_without_the_capability() {
        let (ctx, _device, packets, _events) = testing::context("clipboard-unsupported").await;
        let plugin = ClipboardPlugin::new();
        publish_text(&plugin, &ctx, "hello").await;
        assert!(packets.try_recv().is_err());
    }

    #[tokio::test]
    async fn publishes_images_to_capable_peers() {
        let path = temporary_file("photo.png", b"not really a png").await;
        let (ctx, device, packets, _events) = testing::context("clipboard-file").await;
        advertise_files(&device).await;
        let plugin = ClipboardPlugin::new();

        plugin
            .publish(
                &ctx.services,
                std::slice::from_ref(&ctx),
                ClipboardContent::Image { path: path.clone() },
            )
            .await;

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.clipboard.file");
        assert_eq!(packet.get_str("filename"), Some("photo.png"));
        assert_eq!(packet.payload_size(), Some(16));
        assert!(packet.payload_port().is_some());

        // The same bytes are not offered twice.
        plugin
            .publish(
                &ctx.services,
                std::slice::from_ref(&ctx),
                ClipboardContent::Image { path: path.clone() },
            )
            .await;
        assert!(packets.try_recv().is_err());

        tokio::fs::remove_dir_all(path.parent().unwrap()).await.ok();
    }

    #[tokio::test]
    async fn file_sharing_can_be_switched_off() {
        let path = temporary_file("off.png", b"bytes").await;
        let services = services_with(
            "clipboard-files-off",
            Arc::new(FakeClipboard::default()),
            ClipboardConfig { share_files: false, ..ClipboardConfig::default() },
        )
        .await;
        let (ctx, device, packets, _events) =
            testing::context_with_services("clipboard-files-off", services).await;
        advertise_files(&device).await;

        ClipboardPlugin::new()
            .publish(
                &ctx.services,
                std::slice::from_ref(&ctx),
                ClipboardContent::Image { path: path.clone() },
            )
            .await;

        assert!(packets.try_recv().is_err(), "the switch must stop the transfer");
        tokio::fs::remove_dir_all(path.parent().unwrap()).await.ok();
    }

    #[tokio::test]
    async fn oversized_files_are_not_offered() {
        let path = temporary_file("big.png", &[0u8; 32]).await;
        let services = services_with(
            "clipboard-files-big",
            Arc::new(FakeClipboard::default()),
            ClipboardConfig { max_file_size_mb: 0, ..ClipboardConfig::default() },
        )
        .await;
        let (ctx, device, packets, _events) =
            testing::context_with_services("clipboard-files-big", services).await;
        advertise_files(&device).await;

        ClipboardPlugin::new()
            .publish(
                &ctx.services,
                std::slice::from_ref(&ctx),
                ClipboardContent::File { path: path.clone() },
            )
            .await;

        assert!(packets.try_recv().is_err(), "an over-limit file must be skipped");
        tokio::fs::remove_dir_all(path.parent().unwrap()).await.ok();
    }

    #[tokio::test]
    async fn a_file_packet_without_a_payload_is_rejected() {
        let (ctx, _device, _packets, _events) = testing::context("clipboard-file-empty").await;
        let mut packet = Packet::new("kdeconnect.clipboard.file");
        packet.set("filename", serde_json::json!("photo.jpg"));
        assert!(ClipboardPlugin::new().handle(&ctx, packet).await.is_err());
    }

    #[tokio::test]
    async fn stale_updates_do_not_overwrite_newer_text() {
        let (ctx, _device, _packets, _events) = testing::context("clipboard-stale").await;
        let plugin = ClipboardPlugin::new();

        let mut fresh = Packet::new("kdeconnect.clipboard");
        fresh.set("content", serde_json::json!("new"));
        fresh.set("timestamp", serde_json::json!(2_000));
        plugin.handle(&ctx, fresh).await.unwrap();

        let mut stale = Packet::new("kdeconnect.clipboard");
        stale.set("content", serde_json::json!("old"));
        stale.set("timestamp", serde_json::json!(1_000));
        plugin.handle(&ctx, stale).await.unwrap();

        // The newest value is the one remembered as sent.
        assert_eq!(
            plugin.last_sent.lock().await.get("0123456789abcdef0123456789abcdef"),
            Some(&Fingerprint::Text("new".to_string()))
        );
    }

    #[tokio::test]
    async fn rejects_a_bad_body() {
        let (ctx, _device, _packets, _events) = testing::context("clipboard-bad").await;
        let mut packet = Packet::new("kdeconnect.clipboard");
        packet.set("content", serde_json::json!(5));
        assert!(ClipboardPlugin::new().handle(&ctx, packet).await.is_err());
    }

    #[tokio::test]
    async fn receive_off_ignores_the_phones_text() {
        let clipboard = Arc::new(FakeClipboard::new(Some("local")));
        let services = services_with(
            "clipboard-receive-off",
            clipboard.clone(),
            ClipboardConfig { receive: false, ..ClipboardConfig::default() },
        )
        .await;
        let (ctx, _device, packets, _events) =
            testing::context_with_services("clipboard-receive-off", services).await;

        let mut packet = Packet::new("kdeconnect.clipboard");
        packet.set("content", serde_json::json!("from the phone"));
        packet.set("timestamp", serde_json::json!(2_000));
        ClipboardPlugin::new().handle(&ctx, packet).await.unwrap();

        assert!(clipboard.written.lock().unwrap().is_empty(), "nothing may reach the desktop");
        assert!(packets.try_recv().is_err(), "nothing may be echoed back");
    }

    #[tokio::test]
    async fn the_opening_exchange_still_sends_ours_when_receiving_is_off() {
        let clipboard = Arc::new(FakeClipboard::new(Some("from the desktop")));
        let services = services_with(
            "clipboard-receive-off-connect",
            clipboard.clone(),
            ClipboardConfig {
                receive: false,
                send: true,
                sync_on_connect: true,
                ..ClipboardConfig::default()
            },
        )
        .await;
        let (ctx, _device, packets, _events) =
            testing::context_with_services("clipboard-receive-off-connect", services).await;

        let mut packet = Packet::new("kdeconnect.clipboard.connect");
        packet.set("content", serde_json::json!("from the phone"));
        ClipboardPlugin::new().handle(&ctx, packet).await.unwrap();

        let sent = packets.recv().await.unwrap();
        assert_eq!(sent.packet_type, "kdeconnect.clipboard");
        assert_eq!(sent.get_str("content"), Some("from the desktop"));
        assert!(clipboard.written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sync_on_connect_needs_the_switch() {
        let clipboard = Arc::new(FakeClipboard::new(Some("from the desktop")));
        let services = services_with(
            "clipboard-no-connect-sync",
            clipboard,
            ClipboardConfig { sync_on_connect: false, ..ClipboardConfig::default() },
        )
        .await;
        let (ctx, device, packets, _events) =
            testing::context_with_services("clipboard-no-connect-sync", services).await;
        advertise(&device).await;

        ClipboardPlugin::new().on_connected(&ctx).await.unwrap();

        assert!(packets.try_recv().is_err(), "the opening sync is off");
    }
}
