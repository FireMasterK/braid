//! The desktop services plugins are allowed to touch.
//!
//! Everything is behind a trait or optional so the daemon can start on a
//! machine missing UPower, PulseAudio, Mutter or a notification server, and so
//! loopback tests can run without any of them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::config::{CallPolicies, ClipboardConfig, TelephonyConfig};
use crate::trust::Certificate;
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use braid_desktop::{
    Action, AutoRemoteInput, BatteryProvider, DEFAULT_NOTIFICATION_SOUND, DisplayNotification,
    MessageStore, MprisService, NotificationIcon, NotificationSender, NullBattery, NullRemoteInput,
    NullScreensaver, NullSessionLock, NullSinks, NullTablet, PactlSinks, RemoteInput, RemotePlayer,
    ScreensaverInhibitor, SessionLock, SinkProvider, TabletInjector, upower_battery,
};
use tokio::sync::{Mutex, RwLock};

/// What the clipboard holds.
///
/// Text is carried inline; an image or file lives at `path` until the daemon
/// has finished with it. The distinction matters because an image may also be
/// offered to applications as raw bytes, while a plain file is pasted as a
/// file URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    /// Plain text.
    Text(String),
    /// Bitmap data, encoded in whatever format `path`'s extension names.
    Image {
        /// Where the encoded image is written.
        path: PathBuf,
    },
    /// A copied file.
    File {
        /// The file itself.
        path: PathBuf,
    },
}

impl ClipboardContent {
    /// The file backing this content, when there is one.
    pub fn path(&self) -> Option<&Path> {
        match self {
            ClipboardContent::Text(_) => None,
            ClipboardContent::Image { path } | ClipboardContent::File { path } => Some(path),
        }
    }
}

/// Reads and writes the desktop clipboard.
///
/// The GNOME Shell extension owns the real clipboard (there is no supported
/// way to read a Wayland clipboard from a background process), so the daemon
/// implements this over `dev.braid.Shell1`.
#[async_trait]
pub trait ClipboardBridge: Send + Sync + std::fmt::Debug {
    /// The current clipboard text, if any.
    async fn read(&self) -> Result<Option<String>>;
    /// Replace the clipboard text.
    async fn write(&self, text: &str) -> Result<()>;

    /// The current clipboard content, whatever kind it is.
    ///
    /// The default reads text, so a bridge that predates image support keeps
    /// working instead of failing the clipboard plugin outright.
    async fn read_content(&self, _max_bytes: u64) -> Result<Option<ClipboardContent>> {
        Ok(self.read().await?.map(ClipboardContent::Text))
    }

    /// Put a file or image on the clipboard.
    async fn write_file(&self, _path: &Path, _is_image: bool) -> Result<()> {
        bail!("this clipboard bridge cannot receive files")
    }
}

/// A clipboard bridge for sessions with no Shell extension.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullClipboard;

#[async_trait]
impl ClipboardBridge for NullClipboard {
    async fn read(&self) -> Result<Option<String>> {
        Ok(None)
    }

    async fn write(&self, _text: &str) -> Result<()> {
        bail!("no clipboard bridge is available")
    }
}

/// One phone notification to display on the desktop.
///
/// This is the broker's view of a `kdeconnect.notification`: every field the
/// protocol carries that a desktop notification can represent, plus the ids
/// needed to route a reply, an action or a dismissal back to the phone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotificationView {
    /// The device that sent it.
    pub device_id: String,
    /// The phone's notification id.
    pub remote_id: String,
    /// The notifying application.
    pub app_name: String,
    /// Summary line.
    pub title: String,
    /// Body text.
    pub body: String,
    /// A downloaded icon, if the phone sent one.
    pub icon: Option<std::path::PathBuf>,
    /// Action buttons; `key` is the name to send back to the phone.
    pub actions: Vec<Action>,
    /// The id an inline reply must carry, when the notification allows one.
    pub reply_id: Option<String>,
    /// Whether the notification asked to stay quiet.
    pub silent: bool,
    /// Urgency, 0 (low) through 2 (critical).
    pub urgency: u8,
    /// Whether the phone allows the notification to be dismissed remotely.
    pub is_clearable: bool,
    /// The peer's timestamp string, when it sent one.
    pub time: Option<String>,
}

/// Shows a phone notification through the best desktop surface available.
///
/// The GNOME Shell implementation lives in `braid-dbus` because it can use the
/// extension's message-tray object, which supports inline replies. A
/// freedesktop fallback is provided by [`DesktopServices`] itself when no
/// bridge is installed.
#[async_trait]
pub trait NotificationBridge: Send + Sync + std::fmt::Debug {
    /// Show a notification and return the token used to withdraw it.
    async fn show(&self, notification: &NotificationView) -> Result<String>;
    /// Withdraw a notification previously returned by [`Self::show`].
    async fn close(&self, token: &str) -> Result<()>;
}

/// One local command offered through the `runcommand` plugin.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LocalCommand {
    /// Stable id the phone sends back.
    pub id: String,
    /// Label shown in the phone's menu.
    pub name: String,
    /// Shell command.
    pub command: String,
}

impl LocalCommand {
    /// Build a command entry.
    pub fn new(id: impl Into<String>, name: impl Into<String>, command: impl Into<String>) -> Self {
        Self { id: id.into(), name: name.into(), command: command.into() }
    }
}

/// The commands braid offers by default: lock, suspend, reboot, power off.
pub fn default_commands() -> Vec<LocalCommand> {
    vec![
        LocalCommand::new("lock", "Lock screen", "loginctl lock-session"),
        LocalCommand::new("suspend", "Suspend", "systemctl suspend"),
        LocalCommand::new("reboot", "Reboot", "systemctl reboot"),
        LocalCommand::new("poweroff", "Power off", "systemctl poweroff"),
    ]
}

/// Players published on behalf of connected phones, keyed by
/// `(device id, player)`.
pub type PublishedPlayers = HashMap<(String, String), Arc<RemotePlayer>>;

/// Pauses and resumes the desktop's media players around a phone call.
///
/// Kept separate from [`braid_desktop::MprisService`] so call handling can be
/// tested without a session bus, and so a missing MPRIS service simply means
/// there is nothing to pause.
#[async_trait]
pub trait MediaPlayers: Send + Sync + std::fmt::Debug {
    /// Pause every local player that is playing, returning the ones paused.
    async fn pause_all_playing(&self) -> Result<Vec<String>>;
    /// Resume the players a previous `pause_all_playing` paused.
    async fn resume_paused(&self, players: &[String]) -> Result<()>;
}

#[async_trait]
impl MediaPlayers for MprisService {
    async fn pause_all_playing(&self) -> Result<Vec<String>> {
        MprisService::pause_all_playing(self).await
    }

    async fn resume_paused(&self, players: &[String]) -> Result<()> {
        MprisService::resume_paused(self, players).await
    }
}

/// Everything a plugin may use.
#[derive(Debug, Clone)]
pub struct DesktopServices {
    /// Battery state.
    pub battery: Arc<dyn BatteryProvider>,
    /// Audio sinks.
    pub sinks: Arc<dyn SinkProvider>,
    /// Remote input injection.
    pub input: Arc<dyn RemoteInput>,
    /// Clipboard access.
    pub clipboard: Arc<dyn ClipboardBridge>,
    /// Session lock state and control.
    pub session: Arc<dyn SessionLock>,
    /// Virtual drawing tablet fed by a peer's stylus.
    pub tablet: Arc<dyn TabletInjector>,
    /// Keeps the screen awake while a peer drives the desktop.
    pub screensaver: Arc<dyn ScreensaverInhibitor>,
    /// Which direction clipboard text may travel, shared with the daemon's bus
    /// objects so a switch flipped in the UI applies to open connections too.
    clipboard_policy: Arc<std::sync::RwLock<ClipboardConfig>>,
    /// Which calls quiet the desktop, shared with the daemon's bus objects so
    /// a change in the UI applies to an ongoing call.
    call_policies: Arc<std::sync::RwLock<crate::config::CallPolicies>>,
    /// Desktop notification sender, absent on headless systems.
    pub notifications: Option<Arc<NotificationSender>>,
    /// The richer notification surface, when one is installed.
    pub notification_bridge: Option<Arc<dyn NotificationBridge>>,
    /// MPRIS access, absent when there is no session bus.
    pub mpris: Option<Arc<MprisService>>,
    /// Pausing local players around a call, absent without a session bus.
    pub media_pauser: Option<Arc<dyn MediaPlayers>>,
    /// Whether the Shell extension draws call notifications itself.
    ///
    /// On GNOME the extension watches the telephony D-Bus properties and shows
    /// its own actionable notification, so braid must not also raise one
    /// through `org.freedesktop.Notifications`. The daemon keeps the flag in
    /// step with the Shell's bus name, which can appear or vanish at any time.
    shell_notifications: Arc<AtomicBool>,
    /// Players published on behalf of connected phones, keyed by
    /// `(device id, player)`.
    pub players: Arc<Mutex<PublishedPlayers>>,
    /// Contacts and SMS cache.
    pub store: Arc<MessageStore>,
    /// Where incoming files are written.
    pub downloads: PathBuf,
    /// Where payloads for a received clipboard image or file are kept.
    pub clipboard_cache: PathBuf,
    /// Where the Shell extension writes an outgoing clipboard image or file.
    pub clipboard_outbox: PathBuf,
    /// Where SFTP mounts are created.
    pub mount_root: PathBuf,
    /// Commands exposed through the `runcommand` plugin.
    pub commands: Arc<RwLock<Vec<LocalCommand>>>,
    /// This device's TLS identity, used when a payload connection is opened or
    /// answered for a file transfer. Set by the manager once the certificate
    /// has been loaded, so a headless test can leave it empty.
    certificate: Arc<std::sync::RwLock<Option<Arc<Certificate>>>>,
}

impl DesktopServices {
    /// Services that touch nothing, for tests and headless runs.
    pub async fn null(downloads: PathBuf) -> Result<Self> {
        let mount_root = std::env::temp_dir().join("braid-mounts");
        std::fs::create_dir_all(&mount_root).ok();
        Ok(Self {
            battery: Arc::new(NullBattery),
            sinks: Arc::new(NullSinks),
            input: Arc::new(NullRemoteInput),
            clipboard: Arc::new(NullClipboard),
            session: Arc::new(NullSessionLock),
            tablet: Arc::new(NullTablet),
            screensaver: Arc::new(NullScreensaver),
            clipboard_policy: Arc::new(std::sync::RwLock::new(ClipboardConfig::default())),
            call_policies: Arc::new(std::sync::RwLock::new(CallPolicies::default())),
            notifications: None,
            notification_bridge: None,
            mpris: None,
            media_pauser: None,
            shell_notifications: Arc::new(AtomicBool::new(false)),
            players: Arc::new(Mutex::new(HashMap::new())),
            store: Arc::new(MessageStore::in_memory().await?),
            clipboard_cache: std::env::temp_dir().join("braid-clipboard-cache"),
            clipboard_outbox: std::env::temp_dir().join("braid-clipboard-out"),
            downloads,
            mount_root,
            commands: Arc::new(RwLock::new(default_commands())),
            certificate: Arc::new(std::sync::RwLock::new(None)),
        })
    }

    /// Record the certificate payload connections authenticate with.
    ///
    /// The manager calls this once the device's certificate is loaded, before
    /// any plugin can run, so every transfer uses the identity the peer paired
    /// with.
    pub fn set_certificate(&self, certificate: Certificate) {
        *self.certificate.write().unwrap() = Some(Arc::new(certificate));
    }

    /// The certificate payload connections authenticate with, once loaded.
    pub fn certificate(&self) -> Option<Arc<Certificate>> {
        self.certificate.read().unwrap().clone()
    }

    /// Replace the battery and sink providers with the real desktop ones.
    pub async fn with_desktop_providers(mut self) -> Self {
        self.battery = upower_battery().await;
        if braid_desktop::PactlSinks::available().await {
            self.sinks = Arc::new(PactlSinks::new());
        }
        self
    }

    /// Offer the commands saved in the configuration.
    ///
    /// The daemon calls this so an edit made over D-Bus survives a restart.
    pub fn with_commands(mut self, commands: Vec<LocalCommand>) -> Self {
        self.commands = Arc::new(RwLock::new(commands));
        self
    }

    /// Use a persistent store instead of the in-memory one.
    pub fn with_store(mut self, store: MessageStore) -> Self {
        self.store = Arc::new(store);
        self
    }

    /// Read and write the clipboard through `bridge`.
    pub fn with_clipboard(mut self, bridge: Arc<dyn ClipboardBridge>) -> Self {
        self.clipboard = bridge;
        self
    }

    /// Read and change the session lock through `lock`.
    pub fn with_session_lock(mut self, lock: Arc<dyn SessionLock>) -> Self {
        self.session = lock;
        self
    }

    /// Send digitizer input to `tablet`.
    pub fn with_tablet(mut self, tablet: Arc<dyn TabletInjector>) -> Self {
        self.tablet = tablet;
        self
    }

    /// Inhibit the screen saver through `screensaver`.
    pub fn with_screensaver(mut self, screensaver: Arc<dyn ScreensaverInhibitor>) -> Self {
        self.screensaver = screensaver;
        self
    }

    /// Keep received clipboard images and files in `dir`.
    pub fn with_clipboard_cache(mut self, dir: PathBuf) -> Self {
        self.clipboard_cache = dir;
        self
    }

    /// Have the Shell extension write outgoing clipboard files to `dir`.
    pub fn with_clipboard_outbox(mut self, dir: PathBuf) -> Self {
        self.clipboard_outbox = dir;
        self
    }

    /// Start from the clipboard policy saved in the configuration.
    pub fn with_clipboard_config(mut self, config: ClipboardConfig) -> Self {
        self.clipboard_policy = Arc::new(std::sync::RwLock::new(config));
        self
    }

    /// The clipboard policy as the UI last set it.
    ///
    /// A poisoned lock only means another thread panicked while writing three
    /// booleans, so the value is still usable.
    pub fn clipboard_config(&self) -> ClipboardConfig {
        self.clipboard_policy
            .read()
            .map(|config| config.clone())
            .unwrap_or_else(|poison| poison.into_inner().clone())
    }

    /// Replace the clipboard policy for connections that are already open.
    pub fn set_clipboard_config(&self, config: ClipboardConfig) {
        let mut policy = self.clipboard_policy.write().unwrap_or_else(|poison| poison.into_inner());
        *policy = config;
    }

    /// Every device's call policy.
    pub fn call_policies(&self) -> CallPolicies {
        self.call_policies
            .read()
            .map(|policies| policies.clone())
            .unwrap_or_else(|poison| poison.into_inner().clone())
    }

    /// The call policy one phone follows.
    pub fn call_policy(&self, device_id: &str) -> TelephonyConfig {
        self.call_policies().for_device(device_id)
    }

    /// Seed the policies from `config.toml` at startup.
    pub fn with_call_policies(mut self, policies: CallPolicies) -> Self {
        self.call_policies = Arc::new(std::sync::RwLock::new(policies));
        self
    }

    /// Replace the default policy for calls that start from now on.
    pub fn set_default_call_policy(&self, config: TelephonyConfig) {
        let mut policies = self.call_policies.write().unwrap_or_else(|poison| poison.into_inner());
        policies.set_global(config);
    }

    /// Give one phone its own policy, or drop it back to the default.
    pub fn set_call_policy_for(&self, device_id: &str, config: Option<TelephonyConfig>) {
        let mut policies = self.call_policies.write().unwrap_or_else(|poison| poison.into_inner());
        policies.set_device(device_id, config);
    }

    /// Create SFTP mounts under `root` rather than the temporary directory.
    pub fn with_mount_root(mut self, root: PathBuf) -> Self {
        self.mount_root = root;
        self
    }

    /// Use the session bus services, keeping the null providers for anything
    /// that is missing.
    pub async fn connect_desktop(mut self) -> Self {
        match NotificationSender::connect().await {
            Ok(sender) => self.notifications = Some(Arc::new(sender)),
            Err(error) => tracing::debug!(%error, "notifications unavailable"),
        }
        match MprisService::connect().await {
            Ok(service) => self = self.with_mpris(Arc::new(service)),
            Err(error) => tracing::debug!(%error, "MPRIS unavailable"),
        }
        self = self.with_desktop_providers().await;
        self.input = Arc::new(AutoRemoteInput::detect().await);
        self
    }

    /// Use `service` to control local players and to pause them around a call.
    pub fn with_mpris(mut self, service: Arc<MprisService>) -> Self {
        self.media_pauser = Some(service.clone());
        self.mpris = Some(service);
        self
    }

    /// Tell plugins that the Shell extension draws call notifications.
    ///
    /// The daemon passes the flag it keeps in step with `dev.braid.Shell`, so
    /// a call is announced once rather than twice no matter which of the two
    /// started first.
    pub fn with_shell_notifications(mut self, enabled: Arc<AtomicBool>) -> Self {
        self.shell_notifications = enabled;
        self
    }

    /// Whether the Shell extension draws call notifications itself.
    pub fn shell_notifications(&self) -> bool {
        self.shell_notifications.load(Ordering::Relaxed)
    }

    /// Use `bridge` for phone notifications instead of plain freedesktop ones.
    pub fn with_notification_bridge(mut self, bridge: Arc<dyn NotificationBridge>) -> Self {
        self.notification_bridge = Some(bridge);
        self
    }

    /// Show a phone notification, returning the token that withdraws it.
    ///
    /// Prefers the installed bridge (the Shell extension, with freedesktop
    /// fallback) and falls back to the plain sender when no bridge is present.
    pub async fn show_notification(&self, notification: &NotificationView) -> Option<String> {
        if let Some(bridge) = self.notification_bridge.as_ref() {
            match bridge.show(notification).await {
                Ok(token) => return Some(token),
                Err(error) => tracing::warn!(%error, "showing a mirrored notification failed"),
            }
        }

        let sender = self.notifications.as_ref()?;
        let display = DisplayNotification {
            app_name: notification.app_name.clone(),
            summary: notification.title.clone(),
            body: notification.body.clone(),
            icon: notification.icon.clone().map(NotificationIcon::File),
            actions: notification.actions.clone(),
            silent: notification.silent,
            sound_name: (!notification.silent).then(|| DEFAULT_NOTIFICATION_SOUND.to_owned()),
            sound_file: None,
            urgency: notification.urgency,
            category: None,
        };
        match sender.show(&display).await {
            Ok(0) => None,
            Ok(id) => Some(format!("fdo:{id}")),
            Err(error) => {
                tracing::warn!(%error, "showing a notification failed");
                None
            }
        }
    }

    /// Withdraw a notification returned by [`Self::show_notification`].
    pub async fn close_notification(&self, token: &str) {
        if let Some(id) = token.strip_prefix("fdo:") {
            if let (Ok(id), Some(sender)) = (id.parse::<u32>(), self.notifications.as_ref())
                && let Err(error) = sender.close(id).await
            {
                tracing::debug!(%error, "withdrawing a notification failed");
            }
            return;
        }

        if let Some(bridge) = self.notification_bridge.as_ref()
            && let Err(error) = bridge.close(token).await
        {
            tracing::debug!(%error, "withdrawing a mirrored notification failed");
        }
    }

    /// Take a notification braid mirrored to the desktop out of the desktop's
    /// tray.
    ///
    /// Mirrored notifications are named after the surface showing them
    /// (`fdo|…` or `gtk|…`), unlike phone notifications, which are named by
    /// their phone id. Returns whether the id named a mirrored notification
    /// and the surface accepted the removal.
    pub async fn close_mirrored_notification(&self, id: &str) -> bool {
        let Some(sender) = self.notifications.as_ref() else {
            return false;
        };
        match sender.close_mirrored(id).await {
            Ok(closed) => closed,
            Err(error) => {
                tracing::debug!(%error, %id, "closing a mirrored notification failed");
                false
            }
        }
    }

    /// Open a URI with the desktop's default application.
    pub async fn open_uri(&self, uri: &str) -> Result<()> {
        let status = tokio::process::Command::new("xdg-open").arg(uri).status().await?;
        if !status.success() {
            bail!("xdg-open exited with {status}");
        }
        Ok(())
    }

    /// Show a desktop notification and return its id, or `0` when no
    /// notification server is attached.
    pub async fn notify(
        &self,
        app_name: &str,
        summary: &str,
        body: &str,
        actions: &[Action],
        silent: bool,
    ) -> u32 {
        let Some(sender) = self.notifications.as_ref() else {
            tracing::info!(%app_name, %summary, %body, "notification (no server attached)");
            return 0;
        };
        match sender.send(app_name, summary, body, actions, silent).await {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(%error, "showing a notification failed");
                0
            }
        }
    }

    /// Show a call notification, optionally with the caller's photo, urgency
    /// and action buttons.
    ///
    /// `category` is passed through to the server so a desktop can group calls
    /// apart from messages. Returns the server's id, or `0` when no server
    /// accepted it.
    ///
    /// The icon bytes come from the phone as base64; an undecodable body is
    /// dropped rather than failing the whole notification, so a call is never
    /// hidden because of a corrupt thumbnail.
    pub async fn notify_call(
        &self,
        summary: &str,
        body: &str,
        thumbnail: Option<&str>,
        actions: &[Action],
        urgency: u8,
        category: &str,
    ) -> u32 {
        let Some(sender) = self.notifications.as_ref() else {
            tracing::info!(%summary, %body, "notification (no server attached)");
            return 0;
        };
        let notification = DisplayNotification {
            app_name: CALL_APP_NAME.to_owned(),
            summary: summary.to_owned(),
            body: body.to_owned(),
            icon: thumbnail.and_then(decode_thumbnail).map(NotificationIcon::Bytes),
            actions: actions.to_vec(),
            silent: false,
            sound_name: Some(DEFAULT_NOTIFICATION_SOUND.to_owned()),
            sound_file: None,
            urgency,
            category: Some(category.to_owned()),
        };
        match sender.show(&notification).await {
            Ok(id) => id,
            Err(error) => {
                tracing::warn!(%error, "showing a call notification failed");
                0
            }
        }
    }

    /// Open a received file with the desktop's default application.
    pub async fn open_path(&self, path: &std::path::Path) -> Result<()> {
        let status = tokio::process::Command::new("xdg-open").arg(path).status().await?;
        if !status.success() {
            bail!("xdg-open exited with {status}");
        }
        Ok(())
    }
}

/// Decode a phone's base64 contact photo into PNG bytes.
///
/// Phones send the bare base64 body, but a data URI is accepted too because
/// the prefix costs nothing to strip.
fn decode_thumbnail(encoded: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;

    let trimmed = encoded.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed.split_once("base64,").map_or(trimmed, |(_, body)| body);
    base64::engine::general_purpose::STANDARD.decode(body).ok()
}

/// The application name braid's own notifications are shown under.
pub const CALL_APP_NAME: &str = "Braid";

/// How many received clipboard files are kept between prunes.
pub const CLIPBOARD_CACHE_ENTRIES: usize = 10;

/// The default cache directory for received clipboard images and files.
pub fn clipboard_cache_dir() -> PathBuf {
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("braid/clipboard")
}

/// The outbox the Shell extension writes outgoing clipboard images and files to.
pub fn clipboard_outbox_dir() -> PathBuf {
    dirs::runtime_dir().unwrap_or_else(std::env::temp_dir).join("braid/clipboard-out")
}

/// Create `dir`, removing anything left over from a previous run.
pub async fn reset_clipboard_dir(dir: &Path) -> Result<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("clearing {}", dir.display()));
        }
    }
    tokio::fs::create_dir_all(dir).await.with_context(|| format!("creating {}", dir.display()))?;
    Ok(())
}

/// Keep only the newest `keep` entries in `dir`.
///
/// The clipboard cache grows by one file per received image or file, so
/// pruning is what stops it from becoming a second Downloads folder.
pub async fn prune_clipboard_dir(dir: &Path, keep: usize) {
    let mut entries = Vec::new();
    let Ok(mut reading) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = reading.next_entry().await {
        let path = entry.path();
        let modified = entry
            .metadata()
            .await
            .and_then(|metadata| metadata.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        entries.push((modified, path));
    }
    if entries.len() <= keep {
        return;
    }
    entries.sort_by_key(|(modified, _)| *modified);
    let remove = entries.len() - keep;
    for (_, path) in entries.into_iter().take(remove) {
        if let Err(error) = tokio::fs::remove_file(&path).await {
            tracing::debug!(%error, path = %path.display(), "removing a clipboard cache entry failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn null_services_are_usable() {
        let services = DesktopServices::null(std::env::temp_dir()).await.unwrap();
        assert!(services.battery.battery().await.is_ok());
        assert!(services.sinks.sinks().await.unwrap().is_empty());
        assert!(services.clipboard.read().await.unwrap().is_none());
        assert!(services.clipboard.write("x").await.is_err());
        let _ = services.notify("app", "summary", "body", &[], false).await;
    }

    #[tokio::test]
    async fn shell_notification_flag_follows_the_shared_state() {
        let flag = Arc::new(AtomicBool::new(false));
        let services = DesktopServices::null(std::env::temp_dir())
            .await
            .unwrap()
            .with_shell_notifications(flag.clone());

        assert!(!services.shell_notifications());
        // The daemon's watcher flips the same allocation when the extension
        // starts; plugins must see that without being rebuilt.
        flag.store(true, Ordering::Relaxed);
        assert!(services.shell_notifications());
    }

    #[tokio::test]
    async fn default_commands_have_unique_ids() {
        let commands = default_commands();
        let mut ids: Vec<&str> = commands.iter().map(|c| c.id.as_str()).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);
        assert!(commands.iter().any(|c| c.id == "lock"));
    }
}
