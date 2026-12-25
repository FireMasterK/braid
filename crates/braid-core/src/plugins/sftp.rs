//! `kdeconnect.sftp` — mount the phone's filesystem with sshfs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use braid_proto::{Packet, Sftp, SftpRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::manager::ManagerEvent;
use crate::plugin::{Plugin, PluginContext, PluginMetadata};

static METADATA: PluginMetadata = PluginMetadata {
    id: "sftp",
    name: "File browser",
    description: "Mount the phone's filesystem and shared folders over SFTP.",
    incoming: &["kdeconnect.sftp", "kdeconnect.sftp.request"],
    outgoing: &["kdeconnect.sftp", "kdeconnect.sftp.request"],
    default_enabled: true,
};

/// How long sshfs may take to establish a mount.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// One folder the peer shares, reachable inside a live mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedFolder {
    /// The name the peer gave it, such as "All files" or "SD Card".
    pub name: String,
    /// Where it appears inside the local mount.
    pub path: PathBuf,
}

/// One live SFTP mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// The `sftp://` URI the phone advertised.
    pub uri: String,
    /// Where sshfs mounted it, so the file manager can be pointed at it.
    pub path: PathBuf,
    /// The folders the phone shared, in its order.
    pub folders: Vec<SharedFolder>,
}

/// SFTP mounts.
#[derive(Debug, Default)]
pub struct SftpPlugin {
    mounts: Arc<Mutex<HashMap<String, Mount>>>,
}

impl SftpPlugin {
    /// A plugin with no mounts.
    pub fn new() -> Self {
        Self::default()
    }

    /// The live mount for a device, if there is one.
    pub async fn mounted(&self, device_id: &str) -> Option<Mount> {
        self.mounts.lock().await.get(device_id).cloned()
    }

    /// Ask a phone to start its SFTP server.
    pub async fn start(&self, ctx: &PluginContext) -> Result<()> {
        ctx.send("kdeconnect.sftp.request", &SftpRequest::start()).await
    }

    /// Tear down the mount for this device.
    pub async fn stop(&self, ctx: &PluginContext) -> Result<()> {
        let device_id = ctx.device_id().await;
        let Some(mount) = self.mounts.lock().await.remove(&device_id) else {
            return Ok(());
        };

        let status = tokio::process::Command::new("fusermount")
            .arg("-u")
            .arg("-z")
            .arg(&mount.path)
            .status()
            .await
            .context("running fusermount")?;
        tokio::fs::remove_dir(&mount.path).await.ok();
        ctx.emit(ManagerEvent::SftpRemoved { device_id }).await;
        if !status.success() {
            bail!("fusermount exited with {status}");
        }
        Ok(())
    }

    async fn mount_device(
        ctx: &PluginContext,
        sftp: Sftp,
        mounts: Arc<Mutex<HashMap<String, Mount>>>,
    ) -> Result<()> {
        let device_id = ctx.device_id().await;
        let peer_address = ctx.peer_address().await.ok();
        let host = sftp
            .ip
            .clone()
            .or_else(|| peer_address.map(|address| address.ip().to_string()))
            .context("the peer did not say where its SFTP server is")?;
        let port = sftp.port.unwrap_or(22);
        let user = sftp.user.clone().unwrap_or_else(|| "kdeconnect".to_string());
        let path = sftp.path.clone().unwrap_or_else(|| "/".to_string());
        let mut shared = shared_folders(&sftp);

        // When the phone lists folders, mount the server root so folders that
        // live outside `path` (an SD card, the camera roll) stay reachable.
        // Otherwise fall back to the single path the packet advertised.
        let mut remote_root = if shared.is_empty() { path.clone() } else { "/".to_string() };

        let mount_point = ctx.services.mount_root.join(&device_id);

        // Peers prefer public-key auth derived from the paired TLS
        // certificate; the password is only a fallback for older versions.
        let key = ctx.config.private_key_path();
        let key = key.exists().then_some(key);

        let password = sftp.password.as_deref();
        if let Err(error) =
            mount_at(&host, port, &user, &remote_root, &mount_point, key.as_deref(), password).await
        {
            // Older phones may refuse to export `/`. Keep the old behaviour
            // of mounting the advertised path rather than failing outright.
            if remote_root != "/" {
                return Err(error);
            }
            tracing::debug!(%error, "mounting the SFTP root failed; retrying at {path}");
            remote_root = path;
            shared.clear();
            mount_at(&host, port, &user, &remote_root, &mount_point, key.as_deref(), password)
                .await?;
        }

        let uri = sftp.uri_for(&host, &remote_root);
        let folders = folder_list(&mount_point, &shared);
        let folder_count = folders.len();
        mounts.lock().await.insert(
            device_id.clone(),
            Mount { uri: uri.clone(), path: mount_point.clone(), folders },
        );
        ctx.emit(ManagerEvent::SftpReady {
            device_id,
            uri: uri.clone(),
            mount_point: mount_point.clone(),
        })
        .await;
        ctx.services
            .notify("Braid", "Files mounted", &mount_point.to_string_lossy(), &[], false)
            .await;
        tracing::info!(
            %uri,
            path = %mount_point.display(),
            folders = folder_count,
            "mounted the phone's filesystem"
        );
        Ok(())
    }
}

/// Start one sshfs process and wait for it to daemonize.
async fn mount_at(
    host: &str,
    port: u16,
    user: &str,
    remote_root: &str,
    mount_point: &Path,
    key: Option<&Path>,
    password: Option<&str>,
) -> Result<()> {
    tokio::fs::create_dir_all(mount_point).await?;

    let remote = format!("{user}@{host}:{remote_root}");
    let mut command = tokio::process::Command::new("sshfs");
    command
        .arg(&remote)
        .arg(mount_point)
        .arg("-p")
        .arg(port.to_string())
        .args([
            "-o",
            "StrictHostKeyChecking=no",
            "-o",
            "UserKnownHostsFile=/dev/null",
            "-o",
            "reconnect",
            "-o",
            "ServerAliveInterval=15",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    // The phone authorises the key derived from braid's paired TLS
    // certificate. Passing it explicitly avoids depending on ssh-agent.
    if let Some(key) = key {
        command.arg("-o").arg(format!("IdentityFile={}", key.display()));
        command.args(["-o", "IdentitiesOnly=yes"]);
    }

    // Without this, ssh prompts on the terminal and never reads the
    // password braid writes to stdin.
    if password.is_some() {
        command.args(["-o", "password_stdin"]);
    }

    let mut child = command.spawn().context("starting sshfs")?;
    if let Some(password) = password
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(password.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.shutdown().await.ok();
    }

    // Drain stderr while waiting, so a chatty failure cannot fill the pipe
    // and deadlock sshfs. The task is abandoned once the mount is up because
    // the daemonized sshfs may keep the descriptor open.
    let mut stderr = child.stderr.take().context("sshfs stderr")?;
    let mut reader = tokio::spawn(async move {
        let mut buffer = Vec::new();
        stderr.read_to_end(&mut buffer).await.ok();
        buffer
    });

    let status = tokio::time::timeout(MOUNT_TIMEOUT, child.wait())
        .await
        .context("sshfs timed out")?
        .context("waiting for sshfs")?;
    if !status.success() {
        let stderr = match tokio::time::timeout(Duration::from_secs(1), &mut reader).await {
            Ok(Ok(buffer)) => buffer,
            _ => Vec::new(),
        };
        reader.abort();
        release_mount(mount_point).await;
        bail!("sshfs exited with {}: {}", status, String::from_utf8_lossy(&stderr).trim());
    }
    reader.abort();
    Ok(())
}

/// Best-effort unmount and cleanup after a failed mount.
async fn release_mount(mount_point: &Path) {
    let _ = tokio::process::Command::new("fusermount")
        .arg("-u")
        .arg("-z")
        .arg(mount_point)
        .status()
        .await;
    tokio::fs::remove_dir(mount_point).await.ok();
}

/// The folders the packet advertises, paired with their names.
///
/// A peer may omit `pathNames`, in which case the last component of each path
/// is used. Entries with blank paths are dropped.
fn shared_folders(sftp: &Sftp) -> Vec<(String, String)> {
    sftp.multi_paths
        .iter()
        .enumerate()
        .filter_map(|(index, remote)| {
            let remote = remote.trim();
            if remote.is_empty() {
                return None;
            }
            let name = sftp
                .path_names
                .get(index)
                .map(|name| name.trim())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| folder_name(remote));
            Some((name, remote.to_owned()))
        })
        .collect()
}

/// A display name for a path the peer did not name.
fn folder_name(remote: &str) -> String {
    remote
        .split('/')
        .rev()
        .find(|component| !component.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "Files".to_string())
}

/// Map a remote path into the mounted filesystem.
///
/// Returns `None` for paths that try to climb out of the mount with `..`.
fn local_folder(mount_point: &Path, remote: &str) -> Option<PathBuf> {
    let mut local = mount_point.to_path_buf();
    for component in remote.split('/') {
        match component {
            "" | "." => {}
            ".." => return None,
            component => local.push(component),
        }
    }
    Some(local)
}

/// The local folder list for a mount, always with at least the mount root.
fn folder_list(mount_point: &Path, shared: &[(String, String)]) -> Vec<SharedFolder> {
    let folders: Vec<SharedFolder> = shared
        .iter()
        .filter_map(|(name, remote)| {
            local_folder(mount_point, remote).map(|path| SharedFolder { name: name.clone(), path })
        })
        .collect();

    if folders.is_empty() {
        vec![SharedFolder { name: "Files".to_string(), path: mount_point.to_path_buf() }]
    } else {
        folders
    }
}

#[async_trait]
impl Plugin for SftpPlugin {
    fn metadata(&self) -> &'static PluginMetadata {
        &METADATA
    }

    async fn handle(&self, ctx: &PluginContext, packet: Packet) -> Result<()> {
        if packet.is("kdeconnect.sftp.request") {
            // braid does not run an SSH server, so it cannot export this
            // desktop's filesystem. Tell the phone instead of hanging.
            let reply = Sftp {
                error_message: Some("This desktop does not export files over SFTP".into()),
                ..Sftp::default()
            };
            return ctx.send("kdeconnect.sftp", &reply).await;
        }

        let sftp: Sftp = serde_json::from_value(serde_json::Value::Object(packet.body))?;
        if sftp.is_error() {
            let message = sftp.error_message.unwrap_or_default();
            let device_id = ctx.device_id().await;
            ctx.services.notify("Braid", "File browser unavailable", &message, &[], false).await;
            ctx.emit(ManagerEvent::Error { device_id: Some(device_id), message }).await;
            return Ok(());
        }

        let ctx = ctx.clone();
        let mounts = self.mounts.clone();
        tokio::spawn(async move {
            if let Err(error) = SftpPlugin::mount_device(&ctx, sftp, mounts).await {
                tracing::warn!(%error, "mounting the phone's filesystem failed");
                ctx.emit(ManagerEvent::Error {
                    device_id: Some(ctx.device_id().await),
                    message: error.to_string(),
                })
                .await;
            }
        });
        Ok(())
    }

    async fn on_disconnected(&self, ctx: &PluginContext) {
        if let Err(error) = self.stop(ctx).await {
            tracing::debug!(%error, "unmounting SFTP failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[tokio::test]
    async fn asking_for_a_mount_sends_a_request() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("sftp").await;
        SftpPlugin::new().start(&ctx).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert_eq!(packet.packet_type, "kdeconnect.sftp.request");
        assert_eq!(packet.get_bool("startBrowsing"), Some(true));
    }

    #[tokio::test]
    async fn errors_are_surfaced() {
        let (ctx, _device, _packets, events) = crate::plugin::testing::context("sftp-error").await;
        let mut packet = Packet::new("kdeconnect.sftp");
        packet.set("errorMessage", serde_json::json!("no server"));
        SftpPlugin::new().handle(&ctx, packet).await.unwrap();
        assert!(matches!(events.recv().await.unwrap(), ManagerEvent::Error { .. }));
    }

    #[tokio::test]
    async fn export_requests_are_refused_with_an_error() {
        let (ctx, _device, packets, _events) = crate::plugin::testing::context("sftp-export").await;
        SftpPlugin::new().handle(&ctx, Packet::new("kdeconnect.sftp.request")).await.unwrap();
        let packet = packets.recv().await.unwrap();
        assert!(packet.get_str("errorMessage").is_some());
    }

    #[test]
    fn shared_folders_pair_names_and_fall_back_to_the_basename() {
        let sftp = Sftp {
            multi_paths: vec![
                "/storage/emulated/0".into(),
                "/storage/0000-0000".into(),
                " /sdcard/DCIM/Camera ".into(),
                String::new(),
            ],
            path_names: vec!["All files".into(), String::new()],
            ..Sftp::default()
        };

        assert_eq!(
            shared_folders(&sftp),
            vec![
                ("All files".to_string(), "/storage/emulated/0".to_string()),
                ("0000-0000".to_string(), "/storage/0000-0000".to_string()),
                ("Camera".to_string(), "/sdcard/DCIM/Camera".to_string()),
            ]
        );
    }

    #[test]
    fn folders_map_into_the_mount_and_cannot_escape_it() {
        let root = Path::new("/run/user/1000/braid/mounts/device");
        let shared = vec![
            ("All files".to_string(), "/storage/emulated/0".to_string()),
            ("SD Card".to_string(), "/storage/0000-0000".to_string()),
        ];

        let folders = folder_list(root, &shared);
        assert_eq!(folders[0].name, "All files");
        assert_eq!(folders[0].path, root.join("storage/emulated/0"));
        assert_eq!(folders[1].path, root.join("storage/0000-0000"));

        let escaped = folder_list(root, &[("Bad".to_string(), "/../../etc".to_string())]);
        assert_eq!(escaped, vec![SharedFolder { name: "Files".into(), path: root.to_path_buf() }]);

        assert_eq!(
            folder_list(root, &[]),
            vec![SharedFolder { name: "Files".into(), path: root.to_path_buf() }]
        );
    }
}
