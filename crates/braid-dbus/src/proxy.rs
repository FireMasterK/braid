//! Client-side proxies.
//!
//! The GNOME Shell extension, the GTK application, the CLI and braid's own
//! shell bridge all talk to the daemon through these, so the method names and
//! argument order live in one place rather than being repeated as strings in
//! four languages.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use async_trait::async_trait;
use braid_core::{ClipboardBridge, ClipboardContent};
use zbus::Connection;
use zbus::OwnedVariant;

use crate::names;

pub use zbus::fdo::ObjectManagerProxy;

/// The daemon itself.
#[zbus::proxy(
    interface = "dev.braid.Daemon1",
    default_service = "dev.braid.Daemon",
    default_path = "/dev/braid/Daemon"
)]
pub trait Daemon {
    /// This installation's device id.
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;

    /// The name peers see.
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;

    /// Rename this device.
    #[zbus(property)]
    fn set_name(&self, name: &str) -> zbus::Result<()>;

    /// This installation's device type.
    #[zbus(property, name = "Type")]
    fn device_type(&self) -> zbus::Result<String>;

    /// Whether peers may discover us.
    #[zbus(property)]
    fn discoverable(&self) -> zbus::Result<bool>;

    /// Turn discovery on or off.
    #[zbus(property)]
    fn set_discoverable(&self, discoverable: bool) -> zbus::Result<()>;

    /// Whether text copied on this desktop is shared with phones.
    #[zbus(property)]
    fn clipboard_send(&self) -> zbus::Result<bool>;

    /// Turn sharing copied text on or off.
    #[zbus(property)]
    fn set_clipboard_send(&self, send: bool) -> zbus::Result<()>;

    /// Whether text a phone copied is put on this desktop's clipboard.
    #[zbus(property)]
    fn clipboard_receive(&self) -> zbus::Result<bool>;

    /// Turn receiving copied text on or off.
    #[zbus(property)]
    fn set_clipboard_receive(&self, receive: bool) -> zbus::Result<()>;

    /// Whether the clipboard is shared as soon as a phone connects.
    #[zbus(property)]
    fn clipboard_sync_on_connect(&self) -> zbus::Result<bool>;

    /// Turn the on-connect sync on or off.
    #[zbus(property)]
    fn set_clipboard_sync_on_connect(&self, sync: bool) -> zbus::Result<()>;

    /// Whether copied images and files are shared with phones.
    #[zbus(property)]
    fn clipboard_share_files(&self) -> zbus::Result<bool>;

    /// Turn image and file sharing on or off.
    #[zbus(property)]
    fn set_clipboard_share_files(&self, share: bool) -> zbus::Result<()>;

    /// Largest clipboard image or file, in megabytes.
    #[zbus(property)]
    fn clipboard_max_file_size(&self) -> zbus::Result<u32>;

    /// Change the clipboard file size limit.
    #[zbus(property)]
    fn set_clipboard_max_file_size(&self, megabytes: u32) -> zbus::Result<()>;

    /// What a ringing phone does to the output volume, for phones without
    /// their own policy.
    #[zbus(property)]
    fn call_ringing_volume(&self) -> zbus::Result<String>;

    /// Change the default ringing volume action.
    #[zbus(property)]
    fn set_call_ringing_volume(&self, value: &str) -> zbus::Result<()>;

    /// Whether a ringing phone pauses local media by default.
    #[zbus(property)]
    fn call_ringing_pause(&self) -> zbus::Result<bool>;

    /// Change whether a ringing phone pauses local media by default.
    #[zbus(property)]
    fn set_call_ringing_pause(&self, pause: bool) -> zbus::Result<()>;

    /// What an answered call does to the output volume by default.
    #[zbus(property)]
    fn call_talking_volume(&self) -> zbus::Result<String>;

    /// Change the default talking volume action.
    #[zbus(property)]
    fn set_call_talking_volume(&self, value: &str) -> zbus::Result<()>;

    /// Whether an answered call mutes the microphone by default.
    #[zbus(property)]
    fn call_talking_microphone(&self) -> zbus::Result<bool>;

    /// Change whether an answered call mutes the microphone by default.
    #[zbus(property)]
    fn set_call_talking_microphone(&self, mute: bool) -> zbus::Result<()>;

    /// Whether an answered call pauses local media by default.
    #[zbus(property)]
    fn call_talking_pause(&self) -> zbus::Result<bool>;

    /// Change whether an answered call pauses local media by default.
    #[zbus(property)]
    fn set_call_talking_pause(&self, pause: bool) -> zbus::Result<()>;

    /// Every device object path.
    #[zbus(property)]
    fn devices(&self) -> zbus::Result<Vec<zbus::OwnedObjectPath>>;

    /// The KDE Connect protocol version.
    #[zbus(property)]
    fn protocol_version(&self) -> zbus::Result<i32>;

    /// Every plugin this build offers: id, name, description, enabled.
    #[zbus(property)]
    fn available_plugins(&self) -> zbus::Result<Vec<(String, String, String, bool)>>;

    /// The commands braid offers phones: id, name and shell command.
    #[zbus(property)]
    fn commands(&self) -> zbus::Result<Vec<(String, String, String)>>;

    /// Replace the commands braid offers phones.
    fn set_commands(&self, commands: Vec<(String, String, String)>) -> zbus::Result<()>;

    /// Turn one plugin on or off for the whole installation.
    fn set_plugin_enabled(&self, plugin: &str, enabled: bool) -> zbus::Result<()>;

    /// Announce ourselves, optionally to one address.
    fn broadcast(&self, address: &str) -> zbus::Result<()>;

    /// Rename this device, as the `SetName` method rather than the property.
    #[zbus(name = "SetName")]
    fn set_name_method(&self, name: &str) -> zbus::Result<()>;
}

/// One paired or nearby device.
#[zbus::proxy(
    interface = "dev.braid.Device1",
    default_service = "dev.braid.Daemon",
    default_path = "/dev/braid/Daemon"
)]
pub trait Device {
    /// Device id.
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;
    /// Device name.
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
    /// Device type.
    #[zbus(property, name = "Type")]
    fn device_type(&self) -> zbus::Result<String>;
    /// Icon name for the UI.
    #[zbus(property)]
    fn icon_name(&self) -> zbus::Result<String>;
    /// Whether a connection is up.
    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;
    /// Whether the devices are paired.
    #[zbus(property)]
    fn paired(&self) -> zbus::Result<bool>;
    /// A human readable description of the connection's encryption.
    #[zbus(property)]
    fn encryption_info(&self) -> zbus::Result<String>;
    /// `unpaired`, `requested`, `incoming` or `paired`.
    #[zbus(property)]
    fn pair_state(&self) -> zbus::Result<String>;
    /// The key both screens show during pairing.
    #[zbus(property)]
    fn verification_key(&self) -> zbus::Result<String>;
    /// Where the device was last reachable.
    #[zbus(property)]
    fn host(&self) -> zbus::Result<String>;
    /// Capabilities the peer advertised.
    #[zbus(property)]
    fn incoming_capabilities(&self) -> zbus::Result<Vec<String>>;
    /// Capabilities braid advertised.
    #[zbus(property)]
    fn outgoing_capabilities(&self) -> zbus::Result<Vec<String>>;
    /// Enabled plugin ids.
    #[zbus(property)]
    fn plugins(&self) -> zbus::Result<Vec<String>>;

    /// Ask the device to pair.
    fn pair(&self) -> zbus::Result<()>;
    /// Forget the pairing.
    fn unpair(&self) -> zbus::Result<()>;
    /// Accept a pairing request.
    fn accept_pair(&self) -> zbus::Result<()>;
    /// Refuse a pairing request.
    fn reject_pair(&self) -> zbus::Result<()>;
    /// Turn one plugin on or off.
    fn set_plugin_enabled(&self, plugin: &str, enabled: bool) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Ping1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Ping1", default_service = "dev.braid.Daemon")]
pub trait Ping {
    /// Send a ping.
    fn send(&self, message: &str) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Battery1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Battery1", default_service = "dev.braid.Daemon")]
pub trait Battery {
    /// Charge percentage, or -1 when unknown.
    #[zbus(property)]
    fn charge(&self) -> zbus::Result<i32>;
    /// Whether the phone is charging.
    #[zbus(property)]
    fn charging(&self) -> zbus::Result<bool>;
    /// `kdeconnect.battery`'s threshold event, 0 when idle.
    #[zbus(property)]
    fn threshold_event(&self) -> zbus::Result<i32>;
    /// Ask for a fresh report.
    fn request(&self) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Share1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Share1", default_service = "dev.braid.Daemon")]
pub trait Share {
    /// Send files by URI.
    fn share_files(&self, uris: &[&str]) -> zbus::Result<()>;
    /// Send text.
    fn share_text(&self, text: &str) -> zbus::Result<()>;
    /// Send a URL.
    fn share_url(&self, url: &str) -> zbus::Result<()>;

    /// A file transfer's progress.
    #[zbus(signal)]
    fn transfer_progress(
        &self,
        uuid: &str,
        filename: &str,
        bytes: u64,
        total: u64,
        sent: bool,
        completed: bool,
    ) -> zbus::Result<()>;

    /// A file finished downloading.
    #[zbus(signal)]
    fn file_received(&self, path: &str) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Clipboard1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Clipboard1", default_service = "dev.braid.Daemon")]
pub trait Clipboard {
    /// When the local clipboard was last published, in milliseconds.
    #[zbus(property)]
    fn local_timestamp(&self) -> zbus::Result<i64>;
    /// Publish text to this device.
    fn send_clipboard(&self, content: &str) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Notifications1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Notifications1", default_service = "dev.braid.Daemon")]
pub trait Notifications {
    /// Mirror a desktop notification to the phone.
    #[allow(clippy::too_many_arguments)]
    fn send(
        &self,
        app_name: &str,
        id: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<String, OwnedVariant>,
        silent: bool,
    ) -> zbus::Result<()>;
    /// Withdraw one mirrored notification.
    fn close(&self, id: &str) -> zbus::Result<()>;
    /// Answer a notification that allows an inline reply.
    fn reply(&self, request_reply_id: &str, message: &str) -> zbus::Result<()>;
    /// Press an action button.
    fn invoke_action(&self, id: &str, key: &str) -> zbus::Result<()>;
    /// Ask the phone to re-send everything it holds.
    fn request_all(&self) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.FindMyPhone1`.
#[zbus::proxy(interface = "dev.braid.Plugin.FindMyPhone1", default_service = "dev.braid.Daemon")]
pub trait FindMyPhone {
    /// Ring the phone.
    fn ring(&self, silent: bool) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Mpris1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Mpris1", default_service = "dev.braid.Daemon")]
pub trait Mpris {
    /// The phone's players, under the names the control methods take.
    #[zbus(property)]
    fn players(&self) -> zbus::Result<Vec<String>>;
    /// Ask for the phone's player list.
    fn request_player_list(&self) -> zbus::Result<()>;
    /// Ask for the current track.
    fn request_now_playing(&self, player: &str) -> zbus::Result<()>;
    /// A transport action: `play`, `pause`, `next`, …
    fn control(&self, player: &str, action: &str) -> zbus::Result<()>;
    /// Set the player's volume, 0-100.
    fn set_volume(&self, player: &str, volume: i32) -> zbus::Result<()>;
    /// Seek by a number of microseconds.
    fn seek(&self, player: &str, offset_microseconds: i64) -> zbus::Result<()>;
    /// Jump to an absolute position in seconds.
    fn set_position(&self, player: &str, position_seconds: i64) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.RunCommand1`.
#[zbus::proxy(interface = "dev.braid.Plugin.RunCommand1", default_service = "dev.braid.Daemon")]
pub trait RunCommand {
    /// The phone's commands: id to label.
    #[zbus(property)]
    fn commands(&self) -> zbus::Result<HashMap<String, String>>;
    /// Ask the phone for its command list.
    fn request_commands(&self) -> zbus::Result<()>;
    /// Run one of the phone's commands.
    fn run(&self, key: &str) -> zbus::Result<()>;
    /// Replace the commands braid offers: id to shell command.
    fn set_commands(&self, commands: HashMap<String, String>) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.SystemVolume1`.
#[zbus::proxy(interface = "dev.braid.Plugin.SystemVolume1", default_service = "dev.braid.Daemon")]
pub trait SystemVolume {
    /// The phone's sinks, as it last advertised them.
    #[zbus(property)]
    fn sinks(&self) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;
    /// Ask the phone for a fresh sink list.
    fn request_sinks(&self) -> zbus::Result<()>;
    /// Set a sink's volume, 0-100.
    fn set_volume(&self, name: &str, volume: i32) -> zbus::Result<()>;
    /// Mute or unmute a sink.
    fn set_muted(&self, name: &str, muted: bool) -> zbus::Result<()>;
    /// Make a sink the phone's default output.
    fn set_default(&self, name: &str) -> zbus::Result<()>;
}

/// `dev.braid.Audio1`, on the daemon object.
#[zbus::proxy(interface = "dev.braid.Audio1", default_service = "dev.braid.Daemon")]
pub trait Audio {
    /// The desktop's own sinks.
    #[zbus(property)]
    fn sinks(&self) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;
    /// Re-publish the local sink list to connected phones.
    fn request_sinks(&self) -> zbus::Result<()>;
    /// Set a local sink's volume, 0-100.
    fn set_volume(&self, name: &str, volume: i32) -> zbus::Result<()>;
    /// Mute or unmute a local sink.
    fn set_muted(&self, name: &str, muted: bool) -> zbus::Result<()>;
    /// Make a local sink the desktop's default output.
    fn set_default(&self, name: &str) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Connectivity1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Connectivity1", default_service = "dev.braid.Daemon")]
pub trait Connectivity {
    /// `lte`, `5g`, `gsm`, … as the phone reported it.
    #[zbus(property)]
    fn network_type(&self) -> zbus::Result<String>;
    /// Signal strength, 0-100.
    #[zbus(property)]
    fn signal_strength(&self) -> zbus::Result<i32>;
    /// The carrier's name.
    #[zbus(property)]
    fn subscription_name(&self) -> zbus::Result<String>;
    /// Ask for a fresh report.
    fn request(&self) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Mousepad1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Mousepad1", default_service = "dev.braid.Daemon")]
pub trait Mousepad {
    /// The keyboard state braid last announced.
    #[zbus(property)]
    fn keyboard_state(&self) -> zbus::Result<bool>;
    /// Send a pointer or button event: `dx`, `dy`, `singleclick`, …
    fn send_pointer(&self, event: HashMap<String, OwnedVariant>) -> zbus::Result<()>;
    /// Send a presenter move: `dx` and `dy` as screen fractions.
    fn send_presenter(&self, event: HashMap<String, OwnedVariant>) -> zbus::Result<()>;
    /// Tell the phone whether the desktop keyboard is open.
    fn send_keyboard_state(&self, state: bool) -> zbus::Result<()>;

    /// A keypress the phone echoed back.
    #[zbus(signal)]
    fn echo(&self, key: &str, special_key: i64) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Sftp1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Sftp1", default_service = "dev.braid.Daemon")]
pub trait Sftp {
    /// Whether a mount is live.
    #[zbus(property)]
    fn mounted(&self) -> zbus::Result<bool>;
    /// Where it is mounted.
    #[zbus(property)]
    fn mount_point(&self) -> zbus::Result<String>;
    /// The `sftp://` URI.
    #[zbus(property)]
    fn uri(&self) -> zbus::Result<String>;
    /// The folders the phone shared, as `(name, local path)`.
    #[zbus(property)]
    fn folders(&self) -> zbus::Result<Vec<(String, String)>>;
    /// Mount the phone's filesystem.
    fn mount(&self) -> zbus::Result<()>;
    /// Unmount it.
    fn unmount(&self) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Contacts1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Contacts1", default_service = "dev.braid.Daemon")]
pub trait Contacts {
    /// The cached address book.
    #[zbus(property)]
    fn contacts(&self) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;
    /// Ask the phone for its uid index.
    fn refresh(&self) -> zbus::Result<()>;
    /// Fetch specific vCards.
    #[zbus(name = "RequestVCards")]
    fn request_vcards(&self, uids: &[&str]) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Sms1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Sms1", default_service = "dev.braid.Daemon")]
pub trait Sms {
    /// Cached conversations, newest first.
    #[zbus(property)]
    fn conversations(&self) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;
    /// Ask for messages in a time range.
    fn request_conversations(&self, range_start: i32, range_end: i32) -> zbus::Result<()>;
    /// Ask for one thread.
    fn request_conversation(&self, thread_id: &str) -> zbus::Result<()>;
    /// Ask for the thread list.
    fn request_threads(&self) -> zbus::Result<()>;
    /// The cached messages in one thread, oldest first.
    fn messages(&self, thread_id: &str) -> zbus::Result<Vec<HashMap<String, OwnedVariant>>>;
    /// Mark every received message in a thread as read.
    fn mark_read(&self, thread_id: &str) -> zbus::Result<()>;
    /// Send a message.
    fn send(&self, addresses: &[&str], body: &str, sub_id: i64) -> zbus::Result<()>;

    /// A message the phone reported.
    #[zbus(signal)]
    fn messages_received(&self, messages: Vec<HashMap<String, OwnedVariant>>) -> zbus::Result<()>;
}

/// `dev.braid.Plugin.Telephony1`.
#[zbus::proxy(interface = "dev.braid.Plugin.Telephony1", default_service = "dev.braid.Daemon")]
pub trait Telephony {
    /// `ringing`, `talking`, `missedCall`, …
    #[zbus(property)]
    fn event(&self) -> zbus::Result<String>;
    /// The caller's name, when known.
    #[zbus(property)]
    fn display_name(&self) -> zbus::Result<String>;
    /// The caller's number, when the phone reported one.
    #[zbus(property)]
    fn address(&self) -> zbus::Result<String>;
    /// Base64 PNG of the caller's photo, when the phone sent one.
    #[zbus(property)]
    fn thumbnail(&self) -> zbus::Result<String>;
    /// What this phone's ring does to the output volume.
    #[zbus(property)]
    fn ringing_volume(&self) -> zbus::Result<String>;
    /// Change what this phone's ring does to the output volume.
    #[zbus(property)]
    fn set_ringing_volume(&self, value: &str) -> zbus::Result<()>;
    /// Whether this phone's ring pauses local media.
    #[zbus(property)]
    fn ringing_pause(&self) -> zbus::Result<bool>;
    /// Change whether this phone's ring pauses local media.
    #[zbus(property)]
    fn set_ringing_pause(&self, pause: bool) -> zbus::Result<()>;
    /// What an answered call on this phone does to the output volume.
    #[zbus(property)]
    fn talking_volume(&self) -> zbus::Result<String>;
    /// Change what an answered call on this phone does to the output volume.
    #[zbus(property)]
    fn set_talking_volume(&self, value: &str) -> zbus::Result<()>;
    /// Whether an answered call on this phone mutes the microphone.
    #[zbus(property)]
    fn talking_microphone(&self) -> zbus::Result<bool>;
    /// Change whether an answered call on this phone mutes the microphone.
    #[zbus(property)]
    fn set_talking_microphone(&self, mute: bool) -> zbus::Result<()>;
    /// Whether an answered call on this phone pauses local media.
    #[zbus(property)]
    fn talking_pause(&self) -> zbus::Result<bool>;
    /// Change whether an answered call on this phone pauses local media.
    #[zbus(property)]
    fn set_talking_pause(&self, pause: bool) -> zbus::Result<()>;
    /// Follow the default call policy again instead of this phone's own.
    fn reset_policy(&self) -> zbus::Result<()>;
    /// Silence the ringing phone.
    ///
    /// This only affects an incoming call's ringer; a connected call keeps the
    /// desktop quiet.
    fn mute(&self) -> zbus::Result<()>;
}

/// The GNOME Shell extension's `dev.braid.Shell1`.
#[zbus::proxy(
    interface = "dev.braid.Shell1",
    default_service = "dev.braid.Shell",
    default_path = "/dev/braid/Shell"
)]
pub trait Shell {
    /// Whether the extension can reach the clipboard.
    #[zbus(property)]
    fn has_clipboard(&self) -> zbus::Result<bool>;
    /// Read the clipboard.
    fn get_clipboard(&self) -> zbus::Result<String>;
    /// Write the clipboard.
    fn set_clipboard(&self, content: &str) -> zbus::Result<()>;
    /// Hand over the current clipboard, whatever kind it is.
    ///
    /// Returns `(Kind, Mimetype, Variant)`: `kind` is `text`, `image`, `file` or
    /// `none`; an image or file arrives as a path inside `out_dir`, text as
    /// the text itself.
    fn export_clipboard(
        &self,
        out_dir: &str,
        max_bytes: u64,
    ) -> zbus::Result<(String, String, String)>;
    /// Put a received image or file on the clipboard.
    fn import_clipboard(&self, path: &str, is_image: bool) -> zbus::Result<()>;
    /// Show a notification; returns its token.
    fn show_notification(
        &self,
        notification: HashMap<String, OwnedVariant>,
    ) -> zbus::Result<String>;
    /// Withdraw a notification by token.
    fn withdraw_notification(&self, token: &str) -> zbus::Result<()>;

    /// The clipboard changed owner.
    #[zbus(signal)]
    fn clipboard_owner_changed(&self, owner: &str) -> zbus::Result<()>;
}

/// A [`ClipboardBridge`] backed by the Shell extension.
///
/// Wayland gives no supported way for a background process to read the
/// clipboard, so braid borrows the shell's.
#[derive(Debug, Clone)]
pub struct ShellClipboard {
    connection: Connection,
    outbox: PathBuf,
}

impl ShellClipboard {
    /// Use `connection`'s `dev.braid.Shell` name, letting the extension write
    /// outgoing images and files into `outbox`.
    pub fn new(connection: Connection, outbox: PathBuf) -> Self {
        Self { connection, outbox }
    }

    async fn proxy(&self) -> Result<ShellProxy<'static>> {
        ShellProxy::builder(&self.connection)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(Into::into)
    }
}

#[async_trait]
impl ClipboardBridge for ShellClipboard {
    async fn read(&self) -> Result<Option<String>> {
        let proxy = self.proxy().await?;
        if !proxy.has_clipboard().await? {
            return Ok(None);
        }
        Ok(Some(proxy.get_clipboard().await?))
    }

    async fn write(&self, text: &str) -> Result<()> {
        self.proxy().await?.set_clipboard(text).await?;
        Ok(())
    }

    async fn read_content(&self, max_bytes: u64) -> Result<Option<ClipboardContent>> {
        let proxy = self.proxy().await?;
        if !proxy.has_clipboard().await? {
            return Ok(None);
        }
        let (kind, _mimetype, value) =
            proxy.export_clipboard(&self.outbox.to_string_lossy(), max_bytes).await?;
        Ok(match kind.as_str() {
            "text" => Some(ClipboardContent::Text(value)),
            "image" => Some(ClipboardContent::Image { path: PathBuf::from(value) }),
            "file" => Some(ClipboardContent::File { path: PathBuf::from(value) }),
            _ => None,
        })
    }

    async fn write_file(&self, path: &Path, is_image: bool) -> Result<()> {
        self.proxy().await?.import_clipboard(&path.to_string_lossy(), is_image).await?;
        Ok(())
    }
}

/// The proxy for one device object, ready to use.
pub async fn device(connection: &Connection, device_id: &str) -> Result<DeviceProxy<'static>> {
    let path = names::device_path(device_id);
    DeviceProxy::builder(connection).path(path).build().await.map_err(Into::into)
}

/// The daemon proxy on an existing connection.
pub async fn daemon(connection: &Connection) -> Result<DaemonProxy<'static>> {
    DaemonProxy::builder(connection).build().await.map_err(Into::into)
}

/// The well-known names and paths, re-exported for clients that would rather
/// not depend on two modules.
pub mod well_known {
    pub use crate::names::{
        BUS_NAME, DAEMON_INTERFACE, DAEMON_PATH, DEVICE_INTERFACE, DEVICE_PATH_PREFIX,
        OBJECT_PATH_ROOT, SHELL_BUS_NAME, SHELL_INTERFACE, SHELL_PATH,
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_the_xml() {
        assert_eq!(names::DAEMON_INTERFACE, "dev.braid.Daemon1");
        assert_eq!(names::DEVICE_INTERFACE, "dev.braid.Device1");
        assert_eq!(names::SHELL_INTERFACE, "dev.braid.Shell1");
        assert_eq!(names::BUS_NAME, "dev.braid.Daemon");
        assert_eq!(names::DAEMON_PATH, "/dev/braid/Daemon");
    }
}
