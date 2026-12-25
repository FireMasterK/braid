//! `kdeconnect.share.request` — files, URLs and text.
//!
//! File shares are two-phase: the packet announces a size and the sender's
//! payload port, then the receiver connects and downloads exactly that many
//! bytes. The download is written to a sibling `.braid-part` file and renamed
//! only after the hash (when the peer sent one) checks out, so a truncated
//! transfer never leaves a corrupt file in the downloads directory.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use braid_proto::{Packet, Share, ShareKind, ShareRequestUpdate};
use crossfire::{AsyncRx, MAsyncTx, mpmc, mpsc};

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};
use crate::transfer::{accept_file, offer_file, sha256_file, unique_path};

/// How long a file transfer may take end to end.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How often a running transfer reports progress.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

static METADATA: PluginMetadata = PluginMetadata {
    id: "share",
    name: "Share",
    description: "Send files, links and text between devices.",
    incoming: &["kdeconnect.share.request", "kdeconnect.share.request.update"],
    outgoing: &["kdeconnect.share.request", "kdeconnect.share.request.update"],
    default_enabled: true,
};

/// Sharing in both directions.
#[derive(Debug, Default, Clone, Copy)]
pub struct SharePlugin;

impl SharePlugin {
    /// Share a text snippet.
    pub async fn share_text(&self, ctx: &PluginContext, text: String) -> Result<()> {
        ctx.send("kdeconnect.share.request", &Share::text(text)).await
    }

    /// Share a URL.
    pub async fn share_url(&self, ctx: &PluginContext, url: String) -> Result<()> {
        ctx.send("kdeconnect.share.request", &Share::url(url)).await
    }

    /// Share a file, serving its bytes from a payload port.
    pub async fn share_file(&self, ctx: &PluginContext, path: PathBuf) -> Result<()> {
        self.share_file_with_totals(ctx, path, None).await
    }

    /// Share several files as one batch.
    ///
    /// The batch is announced with `kdeconnect.share.request.update` first, and
    /// every file packet repeats the totals, so a receiver can show a single
    /// progress bar for the whole set. A single file takes the plain path.
    pub async fn share_files(&self, ctx: &PluginContext, paths: Vec<PathBuf>) -> Result<()> {
        if paths.len() <= 1 {
            return match paths.into_iter().next() {
                Some(path) => self.share_file(ctx, path).await,
                None => Ok(()),
            };
        }

        let mut total = 0u64;
        for path in &paths {
            let metadata = tokio::fs::metadata(path)
                .await
                .with_context(|| format!("reading {}", path.display()))?;
            if !metadata.is_file() {
                bail!("{} is not a regular file", path.display());
            }
            total = total.saturating_add(metadata.len());
        }
        let totals = (paths.len() as i64, total as i64);
        ctx.send(
            "kdeconnect.share.request.update",
            &ShareRequestUpdate {
                number_of_files: Some(totals.0),
                total_payload_size: Some(totals.1),
            },
        )
        .await?;

        for path in paths {
            self.share_file_with_totals(ctx, path, Some(totals)).await?;
        }
        Ok(())
    }

    /// Share one file, optionally tagging it with its batch's totals.
    async fn share_file_with_totals(
        &self,
        ctx: &PluginContext,
        path: PathBuf,
        totals: Option<(i64, i64)>,
    ) -> Result<()> {
        let metadata = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        if !metadata.is_file() {
            bail!("{} is not a regular file", path.display());
        }

        let filename = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "braid-file".to_string());
        let hash = sha256_file(&path).await?;

        let mut share = Share::file(filename.clone());
        share.payload_hash = Some(hash);
        share.last_modified = metadata.modified().ok().and_then(|modified| {
            modified
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .map(|since| since.as_millis() as i64)
        });
        if let Some((number_of_files, total_payload_size)) = totals {
            share.number_of_files = Some(number_of_files);
            share.total_payload_size = Some(total_payload_size);
        }
        let packet = Packet::from_serializable("kdeconnect.share.request", &share)?;

        let device_name = ctx.device_name().await;
        let device_id = ctx.device_id().await;
        let transfer_id = crate::random::uuid_v4().to_string();
        let total = metadata.len();
        let events = ctx.events.clone();
        let (ticks, received) = mpsc::unbounded_async();
        let ticks = ticks.into_async();
        let transfer = offer_file(ctx, packet, path, TRANSFER_TIMEOUT, Some(ticks)).await?;

        tokio::spawn(async move {
            let relay = relay_progress(
                received,
                ProgressReport {
                    events: events.clone(),
                    device_id: device_id.clone(),
                    uuid: transfer_id.clone(),
                    filename: filename.clone(),
                    total,
                    sent: true,
                },
            );
            let (joined, bytes) = tokio::join!(transfer, relay);
            let result = match joined {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            };
            let completed = result.is_ok();
            events
                .send(ManagerEvent::TransferProgress {
                    device_id,
                    uuid: transfer_id,
                    filename,
                    bytes: if completed { total } else { bytes },
                    total,
                    sent: true,
                    completed: true,
                })
                .await
                .ok();
            match result {
                Ok(stats) => tracing::info!(
                    device = %device_name,
                    bytes = stats.bytes,
                    "file share completed"
                ),
                Err(error) => tracing::info!(error = %format!("{error:#}"), "file share failed"),
            }
        });

        Ok(())
    }
}

/// What a running transfer tells the UI about itself.
///
/// Borrowed by [`relay_progress`], which emits one manager event per interval
/// and returns the last byte count it saw so the caller can report the final
/// state along with whether the transfer succeeded.
struct ProgressReport {
    events: MAsyncTx<mpmc::Array<ManagerEvent>>,
    device_id: String,
    uuid: String,
    filename: String,
    total: u64,
    sent: bool,
}

impl ProgressReport {
    async fn emit(&self, bytes: u64, completed: bool) {
        self.events
            .send(ManagerEvent::TransferProgress {
                device_id: self.device_id.clone(),
                uuid: self.uuid.clone(),
                filename: self.filename.clone(),
                bytes,
                total: self.total,
                sent: self.sent,
                completed,
            })
            .await
            .ok();
    }
}

/// Put a sender's modification time back onto a received file.
///
/// The timestamp is advisory: a peer that sends nonsense, or a filesystem that
/// refuses the change, must not fail the transfer that already succeeded.
async fn restore_modified(path: &std::path::Path, millis: i64) {
    let Ok(millis) = u64::try_from(millis) else {
        return;
    };
    let time = std::time::UNIX_EPOCH + Duration::from_millis(millis);
    let path = path.to_owned();
    let result = tokio::task::spawn_blocking(move || {
        std::fs::File::options().write(true).open(&path)?.set_modified(time)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(%error, "restoring a file's timestamp failed"),
        Err(error) => tracing::debug!(%error, "restoring a file's timestamp panicked"),
    }
}

/// Coalesce a transfer's byte counts into at most one event per interval.
///
/// Returns the last byte count seen, which is the amount that actually moved
/// when a transfer fails part way.
async fn relay_progress(ticks: AsyncRx<mpsc::List<u64>>, report: ProgressReport) -> u64 {
    let mut last = 0;
    let mut reported = 0;
    loop {
        match tokio::time::timeout(PROGRESS_INTERVAL, ticks.recv()).await {
            Ok(Ok(bytes)) => last = bytes,
            // The sender is gone, so the transfer is over.
            Ok(Err(_)) => return last,
            Err(_) => {
                if last != reported {
                    report.emit(last, false).await;
                    reported = last;
                }
            }
        }
    }
}

#[async_trait]
impl Plugin for SharePlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.share.request.update") {
            let update: ShareRequestUpdate =
                serde_json::from_value(serde_json::Value::Object(packet.body))?;
            ctx.emit(ManagerEvent::ShareBatch {
                device_id: ctx.device_id().await,
                number_of_files: update.number_of_files.unwrap_or(1),
                total_payload_size: update.total_payload_size.unwrap_or(0),
            })
            .await;
            return Ok(());
        }

        let share: Share = serde_json::from_value(serde_json::Value::Object(packet.body.clone()))?;
        let device_id = ctx.device_id().await;

        match share.kind() {
            ShareKind::Text | ShareKind::Url => {
                let text = share.text.clone().or_else(|| share.url.clone()).unwrap_or_default();
                if text.is_empty() {
                    return Ok(());
                }
                let kind = if share.url.is_some() { "url" } else { "text" };
                ctx.services
                    .notify(
                        "Braid",
                        &format!("Shared from {}", ctx.device_name().await),
                        &text,
                        &[],
                        false,
                    )
                    .await;
                ctx.emit(ManagerEvent::Share { device_id, kind: kind.into(), text }).await;
            }
            ShareKind::File => {
                let filename =
                    share.safe_filename().context("the file share had no usable name")?;
                // A size is normally announced; a missing or negative one means
                // the sender streams until it closes the socket.
                let size = packet.payload_size();
                if size.is_none() && packet.payload_transfer_info().is_none() {
                    bail!("the file share announced no payload");
                }
                let total = size.unwrap_or(0);

                tokio::fs::create_dir_all(&ctx.services.downloads).await?;
                let destination = unique_path(&ctx.services.downloads, &filename);

                let destination_for_send = destination.clone();
                let hash = share.payload_hash.clone();
                let last_modified = share.last_modified;
                let open_when_done = share.open.unwrap_or(false);
                let device_name = ctx.device_name().await;
                let device_id_for_task = device_id.clone();
                let services = ctx.services.clone();
                let events = ctx.events.clone();
                let transfer_id = crate::random::uuid_v4().to_string();
                let ctx_for_task = ctx.clone();
                let packet_for_task = packet.clone();
                tokio::spawn(async move {
                    let (ticks, progress) = mpsc::unbounded_async();
                    let ticks = ticks.into_async();
                    let transfer = accept_file(
                        &ctx_for_task,
                        &packet_for_task,
                        destination_for_send.clone(),
                        hash,
                        TRANSFER_TIMEOUT,
                        Some(ticks),
                    );
                    let relay = relay_progress(
                        progress,
                        ProgressReport {
                            events: events.clone(),
                            device_id: device_id_for_task.clone(),
                            uuid: transfer_id.clone(),
                            filename: filename.clone(),
                            total,
                            sent: false,
                        },
                    );
                    let (result, bytes) = tokio::join!(transfer, relay);
                    let completed = result.is_ok();
                    events
                        .send(ManagerEvent::TransferProgress {
                            device_id: device_id_for_task.clone(),
                            uuid: transfer_id,
                            filename,
                            bytes: if completed { total.max(bytes) } else { bytes },
                            total: if completed { total.max(bytes) } else { total },
                            sent: false,
                            completed: true,
                        })
                        .await
                        .ok();
                    match result {
                        Ok(stats) => {
                            tracing::info!(
                                device = %device_name,
                                path = %destination_for_send.display(),
                                bytes = stats.bytes,
                                "file received"
                            );
                            if let Some(last_modified) = last_modified {
                                restore_modified(&destination_for_send, last_modified).await;
                            }
                            if open_when_done
                                && let Err(error) = services.open_path(&destination_for_send).await
                            {
                                tracing::debug!(%error, "opening a received file failed");
                            }
                            // The Shell extension turns `FileReceived` into a
                            // notification with an Open button. Raising one
                            // here too would show the file twice.
                            if !services.shell_notifications() {
                                services
                                    .notify(
                                        "Braid",
                                        &format!("File from {device_name}"),
                                        &destination_for_send
                                            .file_name()
                                            .map(|name| name.to_string_lossy().into_owned())
                                            .unwrap_or_default(),
                                        &[],
                                        false,
                                    )
                                    .await;
                            }
                            let _ = events
                                .send(ManagerEvent::FileReceived {
                                    device_id: device_id_for_task,
                                    path: destination_for_send,
                                })
                                .await;
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %format!("{error:#}"),
                                "receiving a file failed"
                            );
                            let _ = events
                                .send(ManagerEvent::Error {
                                    device_id: Some(device_id_for_task),
                                    message: error.to_string(),
                                })
                                .await;
                        }
                    }
                });
            }
            ShareKind::Unknown => {
                tracing::debug!("ignoring an empty share request");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn text_shares_reach_the_ui() {
        let (ctx, _device, _packets, events) = crate::plugin::testing::context("share-text").await;
        let mut packet = Packet::new("kdeconnect.share.request");
        packet.set("text", serde_json::json!("https://example.com"));
        SharePlugin.handle(&ctx, packet).await.unwrap();

        match events.recv().await.unwrap() {
            ManagerEvent::Share { kind, text, .. } => {
                assert_eq!(kind, "text");
                assert_eq!(text, "https://example.com");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn url_shares_are_distinguished() {
        let (ctx, _device, _packets, events) = crate::plugin::testing::context("share-url").await;
        let mut packet = Packet::new("kdeconnect.share.request");
        packet.set("url", serde_json::json!("https://example.com"));
        SharePlugin.handle(&ctx, packet).await.unwrap();
        match events.recv().await.unwrap() {
            ManagerEvent::Share { kind, text, .. } => {
                assert_eq!(kind, "url");
                assert_eq!(text, "https://example.com");
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn outgoing_files_announce_a_payload() {
        let directory = std::env::temp_dir().join(format!("braid-share-{}", std::process::id()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let path = directory.join("hello.txt");
        tokio::fs::write(&path, b"hello braid").await.unwrap();

        let (ctx, _device, packets, _events) = crate::plugin::testing::context("share-file").await;
        SharePlugin.share_file(&ctx, path).await.unwrap();

        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.share.request");
        assert_eq!(packet.get_str("filename"), Some("hello.txt"));
        assert_eq!(packet.payload_size(), Some(11));
        assert!(packet.payload_port().is_some());
        assert_eq!(packet.get_str("payloadHash").map(str::len), Some(64));
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn a_multi_file_share_announces_its_totals() {
        let directory =
            std::env::temp_dir().join(format!("braid-share-batch-{}", std::process::id()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let first = directory.join("one.txt");
        let second = directory.join("two.txt");
        tokio::fs::write(&first, b"hello").await.unwrap();
        tokio::fs::write(&second, b"world!").await.unwrap();

        let (ctx, _device, packets, _events) = crate::plugin::testing::context("share-batch").await;
        SharePlugin.share_files(&ctx, vec![first, second]).await.unwrap();

        let update = packets.recv().await.unwrap();
        assert_eq!(update.packet_type, "kdeconnect.share.request.update");
        assert_eq!(update.get_i64("numberOfFiles"), Some(2));
        assert_eq!(update.get_i64("totalPayloadSize"), Some(11));

        for expected in ["one.txt", "two.txt"] {
            let packet = packets.recv().await.unwrap();
            assert_eq!(packet.packet_type, "kdeconnect.share.request");
            assert_eq!(packet.get_str("filename"), Some(expected));
            assert_eq!(packet.get_i64("numberOfFiles"), Some(2));
            assert_eq!(packet.get_i64("totalPayloadSize"), Some(11));
            assert!(packet.get_i64("lastModified").is_some());
        }
        tokio::fs::remove_dir_all(directory).await.ok();
    }

    #[tokio::test]
    async fn a_batch_announcement_reaches_the_ui() {
        let (ctx, _device, _packets, events) =
            crate::plugin::testing::context("share-batch-event").await;
        let mut packet = Packet::new("kdeconnect.share.request.update");
        packet.set("numberOfFiles", serde_json::json!(4));
        packet.set("totalPayloadSize", serde_json::json!(9000));
        SharePlugin.handle(&ctx, packet).await.unwrap();

        match events.recv().await.unwrap() {
            ManagerEvent::ShareBatch { number_of_files, total_payload_size, .. } => {
                assert_eq!(number_of_files, 4);
                assert_eq!(total_payload_size, 9000);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[tokio::test]
    async fn unique_paths_avoid_collisions() {
        let directory =
            std::env::temp_dir().join(format!("braid-share-unique-{}", std::process::id()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        tokio::fs::write(directory.join("a.txt"), b"x").await.unwrap();
        assert_eq!(unique_path(&directory, "a.txt"), directory.join("a (1).txt"));
        assert_eq!(unique_path(&directory, "b.txt"), directory.join("b.txt"));
        tokio::fs::remove_dir_all(directory).await.ok();
    }
}
