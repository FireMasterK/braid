//! The daemon, as the application sees it.
//!
//! Every read and write goes over the session bus through the proxies in
//! `braid-dbus`. The application never touches the configuration files or the
//! database, so a running daemon is the single writer and the UI cannot drift
//! from what the network actually does.

use std::collections::HashMap;
use std::future::Future;

use anyhow::{Context, Result};
use braid_dbus::names;
use braid_dbus::proxy::{
    DaemonProxy, DeviceProxy, RunCommandProxy, SftpProxy, SmsProxy, TelephonyProxy,
};
use crossfire::{AsyncRx, mpsc};
use zbus::Connection;
use zbus::OwnedVariant;

/// One device the daemon knows about.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeviceSummary {
    /// Device id.
    pub id: String,
    /// Name the user sees.
    pub name: String,
    /// `phone`, `tablet`, `desktop`, …
    pub device_type: String,
    /// Symbolic icon name.
    pub icon_name: String,
    /// Whether a transport is up.
    pub connected: bool,
    /// Whether the pair handshake finished.
    pub paired: bool,
    /// `unpaired`, `requested`, `incoming` or `paired`.
    pub pair_state: String,
    /// The key both sides show while pairing.
    pub verification_key: String,
    /// Enabled plugin ids.
    pub plugins: Vec<String>,
    /// Battery percentage and charging state, when the phone reported one.
    pub battery: Option<(i32, bool)>,
    /// The last telephony event, e.g. `ringing` or `talking`, empty when idle.
    pub telephony_event: String,
    /// The caller's name, when the phone knows one.
    pub telephony_name: String,
    /// The caller's number, when the phone reported one.
    pub telephony_address: String,
    /// The phone's mobile network type (`LTE`, `5G`, …), empty when unknown.
    pub network_type: String,
    /// The phone's cellular signal, in bars (`0`–`4`), `0` when unknown.
    pub signal_strength: i32,
    /// The subscription (SIM) the network report is for.
    pub subscription_name: String,
}

impl DeviceSummary {
    /// A one-line status for lists.
    ///
    /// While a pairing is in flight the verification key is part of the line:
    /// both devices show the same eight characters and the user compares them,
    /// so the key has to be visible without opening anything.
    pub fn status(&self) -> String {
        let mut parts = vec![match self.pair_state.as_str() {
            "incoming" => "Pairing requested".to_owned(),
            "requested" => "Pairing…".to_owned(),
            _ if self.paired && self.connected => "Connected".to_owned(),
            _ if self.paired => "Paired, offline".to_owned(),
            _ if self.connected => "Connected, not paired".to_owned(),
            _ => "Not paired".to_owned(),
        }];

        if let Some(key) = self.pairing_key() {
            parts.push(format!("key {key}"));
        }

        if let Some(call) = self.call_status() {
            parts.push(call);
        }

        match self.battery {
            Some((charge, true)) if charge >= 0 => parts.push(format!("{charge}% (charging)")),
            Some((charge, false)) if charge >= 0 => parts.push(format!("{charge}%")),
            _ => {}
        }

        if let Some(network) = self.network_status() {
            parts.push(network);
        }

        parts.join(" · ")
    }

    /// The phone's cellular network, when it reported one.
    ///
    /// The report has no "seen" flag, so an all-zero report means the phone
    /// never sent one; showing "Mobile network" for it would be noise.
    pub fn network_status(&self) -> Option<String> {
        if self.network_type.is_empty() && self.signal_strength <= 0 {
            return None;
        }

        let mut text = if self.network_type.is_empty() {
            "Mobile network".to_owned()
        } else {
            self.network_type.clone()
        };

        if self.signal_strength > 0 {
            let bars = self.signal_strength.min(4);
            text.push_str(&format!(" {bars}/4"));
        }

        Some(text)
    }

    /// The live call, as one short phrase, or `None` when idle.
    ///
    /// A call is worth interrupting the status line for: it outranks the
    /// connection state and the battery, which are not time-sensitive.
    pub fn call_status(&self) -> Option<String> {
        let state = match self.telephony_event.as_str() {
            "ringing" => "Incoming call",
            "talking" => "In call",
            _ => return None,
        };
        let who = match (self.telephony_name.is_empty(), self.telephony_address.is_empty()) {
            (false, _) => self.telephony_name.as_str(),
            (true, false) => self.telephony_address.as_str(),
            (true, true) => return Some(state.to_owned()),
        };
        Some(format!("{state} · {who}"))
    }

    /// Whether a pairing exchange is in flight.
    pub fn is_pairing(&self) -> bool {
        matches!(self.pair_state.as_str(), "incoming" | "requested")
    }

    /// The key the user compares, while a pairing is in flight.
    ///
    /// The daemon clears the property once the exchange ends, so a non-empty
    /// key is itself the signal that there is something to compare.
    pub fn pairing_key(&self) -> Option<&str> {
        (!self.verification_key.is_empty()).then_some(self.verification_key.as_str())
    }
}

/// One plugin this build offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginInfo {
    /// Plugin id.
    pub id: String,
    /// Human-readable name.
    pub name: String,
    /// What the plugin does.
    pub description: String,
    /// Whether it is switched on.
    pub enabled: bool,
}

/// One command braid offers phones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandInfo {
    /// Stable id the phone sends back.
    pub id: String,
    /// Label shown in the phone's menu.
    pub name: String,
    /// Shell command.
    pub command: String,
}

/// What a phone's SFTP mount currently looks like.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SftpStatus {
    /// Whether a mount is live.
    pub mounted: bool,
    /// The `sftp://` URI the phone advertised.
    pub uri: String,
    /// The local mount point.
    pub mount_point: String,
    /// The phone's shared folders, as `(name, local path)`.
    pub folders: Vec<(String, String)>,
}

/// How clipboard text is shared with phones.
///
/// These are the daemon's settings, not the extension's: the extension can
/// only read and write the clipboard, while the plugin that decides whether to
/// share it lives here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClipboardSettings {
    /// Send text copied on this desktop to connected phones.
    pub send: bool,
    /// Put text a phone copied on this desktop's clipboard.
    pub receive: bool,
    /// Share the clipboard as soon as a phone connects.
    pub sync_on_connect: bool,
    /// Share copied images and files, not just text.
    pub share_files: bool,
    /// Largest image or file, in megabytes.
    pub max_file_size_mb: u32,
}

/// How a call affects this desktop's audio and media.
///
/// The same five choices exist globally and per phone. A phone with its own
/// policy ignores the global one, which is the only way one machine can treat a
/// work phone differently from a personal one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallSettings {
    /// What ringing does to the output volume: `nothing`, `lower`, `mute` or
    /// `restore`.
    pub ringing_volume: String,
    /// Whether ringing pauses local media.
    pub ringing_pause: bool,
    /// What an answered call does to the output volume.
    pub talking_volume: String,
    /// Whether an answered call mutes the microphone.
    pub talking_microphone: bool,
    /// Whether an answered call pauses local media.
    pub talking_pause: bool,
}

/// The daemon's own properties.
#[derive(Debug, Clone, Default)]
pub struct DaemonInfo {
    /// This installation's device id.
    pub id: String,
    /// The name peers see.
    pub name: String,
    /// This installation's device type.
    pub device_type: String,
    /// Whether discovery announcements go out.
    pub discoverable: bool,
    /// How clipboard text is shared with phones.
    pub clipboard: ClipboardSettings,
    /// The default call policy, for phones without their own.
    pub calls: CallSettings,
    /// The protocol version peers see.
    pub protocol_version: i32,
    /// Every plugin this build offers.
    pub plugins: Vec<PluginInfo>,
    /// The commands braid offers phones.
    pub commands: Vec<CommandInfo>,
}

/// One cached SMS conversation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConversationInfo {
    /// Thread id, as the cache names it: the phone's numeric id or a `local:`
    /// id for a conversation the phone has not reported back yet.
    pub thread_id: String,
    /// The other party's number.
    pub address: String,
    /// Their name, when a contact matched.
    pub name: Option<String>,
    /// The last message in the thread.
    pub last_message: String,
    /// When it was sent, in milliseconds.
    pub last_date: i64,
    /// How many messages are unread.
    pub unread: i64,
}

impl ConversationInfo {
    /// The label for the conversation list.
    pub fn title(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.address.clone())
    }
}

/// One cached contact, used to start a conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContactInfo {
    /// The uid the phone assigns.
    pub uid: String,
    /// Display name.
    pub name: String,
    /// Every number the contact has.
    pub addresses: Vec<String>,
}

/// One SMS, as the phone reported it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageInfo {
    /// Message id.
    pub id: String,
    /// Thread id.
    pub thread_id: String,
    /// The other party's number.
    pub address: String,
    /// The text.
    pub body: String,
    /// When it was sent, in milliseconds.
    pub date: i64,
    /// Whether the user sent it.
    pub sent: bool,
}

/// The session bus connection, and the calls the UI makes.
#[derive(Debug, Clone)]
pub struct Client {
    connection: Connection,
}

impl Client {
    /// Connect to the session bus.
    pub async fn connect() -> Result<Self> {
        let connection = Connection::session().await.context("connecting to the session bus")?;

        Ok(Self { connection })
    }

    /// The daemon proxy.
    pub async fn daemon(&self) -> Result<DaemonProxy<'static>> {
        DaemonProxy::builder(&self.connection)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .context("the braid daemon is not running")
    }

    /// Ask the bus to activate the daemon, then wait for it to answer.
    pub async fn start(&self) -> Result<()> {
        let daemon = self.daemon().await?;
        daemon.protocol_version().await.context("the braid daemon did not start")?;

        Ok(())
    }

    /// The daemon's own properties.
    pub async fn daemon_info(&self) -> Result<DaemonInfo> {
        let daemon = self.daemon().await?;
        let (
            id,
            name,
            device_type,
            discoverable,
            clipboard_send,
            clipboard_receive,
            clipboard_sync_on_connect,
            clipboard_share_files,
            clipboard_max_file_size,
            call_ringing_volume,
            call_ringing_pause,
            call_talking_volume,
            call_talking_microphone,
            call_talking_pause,
            protocol_version,
            plugins,
            commands,
        ) = tokio::try_join!(
            daemon.id(),
            daemon.name(),
            daemon.device_type(),
            daemon.discoverable(),
            daemon.clipboard_send(),
            daemon.clipboard_receive(),
            daemon.clipboard_sync_on_connect(),
            daemon.clipboard_share_files(),
            daemon.clipboard_max_file_size(),
            daemon.call_ringing_volume(),
            daemon.call_ringing_pause(),
            daemon.call_talking_volume(),
            daemon.call_talking_microphone(),
            daemon.call_talking_pause(),
            daemon.protocol_version(),
            daemon.available_plugins(),
            daemon.commands(),
        )?;

        Ok(DaemonInfo {
            id,
            name,
            device_type,
            discoverable,
            clipboard: ClipboardSettings {
                send: clipboard_send,
                receive: clipboard_receive,
                sync_on_connect: clipboard_sync_on_connect,
                share_files: clipboard_share_files,
                max_file_size_mb: clipboard_max_file_size,
            },
            calls: CallSettings {
                ringing_volume: call_ringing_volume,
                ringing_pause: call_ringing_pause,
                talking_volume: call_talking_volume,
                talking_microphone: call_talking_microphone,
                talking_pause: call_talking_pause,
            },
            protocol_version,
            plugins: plugins
                .into_iter()
                .map(|(id, name, description, enabled)| PluginInfo {
                    id,
                    name,
                    description,
                    enabled,
                })
                .collect(),
            commands: commands
                .into_iter()
                .map(|(id, name, command)| CommandInfo { id, name, command })
                .collect(),
        })
    }

    /// Rename this installation.
    pub async fn set_name(&self, name: &str) -> Result<()> {
        self.daemon().await?.set_name_method(name).await?;

        Ok(())
    }

    /// Turn discovery announcements on or off.
    pub async fn set_discoverable(&self, discoverable: bool) -> Result<()> {
        self.daemon().await?.set_discoverable(discoverable).await?;

        Ok(())
    }

    /// Share text copied on this desktop with phones.
    pub async fn set_clipboard_send(&self, send: bool) -> Result<()> {
        self.daemon().await?.set_clipboard_send(send).await?;

        Ok(())
    }

    /// Put text a phone copied on this desktop's clipboard.
    pub async fn set_clipboard_receive(&self, receive: bool) -> Result<()> {
        self.daemon().await?.set_clipboard_receive(receive).await?;

        Ok(())
    }

    /// Share the clipboard as soon as a phone connects.
    pub async fn set_clipboard_sync_on_connect(&self, sync: bool) -> Result<()> {
        self.daemon().await?.set_clipboard_sync_on_connect(sync).await?;

        Ok(())
    }

    /// Share copied images and files, not just text.
    pub async fn set_clipboard_share_files(&self, share: bool) -> Result<()> {
        self.daemon().await?.set_clipboard_share_files(share).await?;

        Ok(())
    }

    /// Set the largest image or file braid will send or accept, in megabytes.
    pub async fn set_clipboard_max_file_size(&self, megabytes: u32) -> Result<()> {
        self.daemon().await?.set_clipboard_max_file_size(megabytes).await?;

        Ok(())
    }

    /// Change the default ringing volume action.
    pub async fn set_call_ringing_volume(&self, action: &str) -> Result<()> {
        self.daemon().await?.set_call_ringing_volume(action).await?;

        Ok(())
    }

    /// Change whether ringing pauses local media by default.
    pub async fn set_call_ringing_pause(&self, pause: bool) -> Result<()> {
        self.daemon().await?.set_call_ringing_pause(pause).await?;

        Ok(())
    }

    /// Change the default talking volume action.
    pub async fn set_call_talking_volume(&self, action: &str) -> Result<()> {
        self.daemon().await?.set_call_talking_volume(action).await?;

        Ok(())
    }

    /// Change whether an answered call mutes the microphone by default.
    pub async fn set_call_talking_microphone(&self, mute: bool) -> Result<()> {
        self.daemon().await?.set_call_talking_microphone(mute).await?;

        Ok(())
    }

    /// Change whether an answered call pauses local media by default.
    pub async fn set_call_talking_pause(&self, pause: bool) -> Result<()> {
        self.daemon().await?.set_call_talking_pause(pause).await?;

        Ok(())
    }

    /// The telephony proxy for one device.
    pub async fn telephony(&self, device_id: &str) -> Result<TelephonyProxy<'static>> {
        let path = names::device_path(device_id);

        TelephonyProxy::builder(&self.connection)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .with_context(|| format!("device {device_id} is gone"))
    }

    /// One phone's call policy.
    ///
    /// The interface reports the effective policy, so the caller compares it
    /// with the default it already has to tell an override from a fallback.
    pub async fn call_settings(&self, device_id: &str) -> Result<CallSettings> {
        let telephony = self.telephony(device_id).await?;
        let (ringing_volume, ringing_pause, talking_volume, talking_microphone, talking_pause) = tokio::try_join!(
            telephony.ringing_volume(),
            telephony.ringing_pause(),
            telephony.talking_volume(),
            telephony.talking_microphone(),
            telephony.talking_pause(),
        )?;

        Ok(CallSettings {
            ringing_volume,
            ringing_pause,
            talking_volume,
            talking_microphone,
            talking_pause,
        })
    }

    /// Give one phone its own call policy.
    pub async fn set_device_call_settings(
        &self,
        device_id: &str,
        settings: &CallSettings,
    ) -> Result<()> {
        let telephony = self.telephony(device_id).await?;
        telephony.set_ringing_volume(&settings.ringing_volume).await?;
        telephony.set_ringing_pause(settings.ringing_pause).await?;
        telephony.set_talking_volume(&settings.talking_volume).await?;
        telephony.set_talking_microphone(settings.talking_microphone).await?;
        telephony.set_talking_pause(settings.talking_pause).await?;

        Ok(())
    }

    /// Drop one phone's policy and follow the default again.
    pub async fn reset_device_call_settings(&self, device_id: &str) -> Result<()> {
        self.telephony(device_id).await?.reset_policy().await?;

        Ok(())
    }

    /// Silence a ringing or ongoing call on one phone.
    pub async fn mute_call(&self, device_id: &str) -> Result<()> {
        self.telephony(device_id).await?.mute().await?;

        Ok(())
    }

    /// Announce this device on the local network.
    pub async fn broadcast(&self) -> Result<()> {
        self.daemon().await?.broadcast("").await?;

        Ok(())
    }

    /// Replace the commands braid offers phones.
    pub async fn set_commands(&self, commands: Vec<CommandInfo>) -> Result<()> {
        let commands = commands
            .into_iter()
            .map(|command| (command.id, command.name, command.command))
            .collect();

        self.daemon().await?.set_commands(commands).await?;

        Ok(())
    }

    /// Turn one plugin on or off.
    pub async fn set_plugin_enabled(&self, plugin: &str, enabled: bool) -> Result<()> {
        self.daemon().await?.set_plugin_enabled(plugin, enabled).await?;

        Ok(())
    }

    /// Every device, ordered by [`sort_devices`].
    pub async fn devices(&self) -> Result<Vec<DeviceSummary>> {
        let manager = zbus::fdo::ObjectManagerProxy::builder(&self.connection)
            .destination(names::BUS_NAME)
            .path(names::OBJECT_PATH_ROOT)
            .build()
            .await
            .context("the braid daemon is not running")?;

        let objects = manager.get_managed_objects().await.context("listing braid's devices")?;
        let mut devices = Vec::new();

        for (path, interfaces) in objects {
            if names::device_id_from_path(path.as_str()).is_none() {
                continue;
            }

            let mut device = None;
            let mut battery_props = None;
            let mut telephony_props = None;
            let mut connectivity_props = None;
            for (interface, props) in &interfaces {
                match interface.as_str() {
                    names::DEVICE_INTERFACE => device = Some(props),
                    "dev.braid.Plugin.Battery1" => battery_props = Some(props),
                    "dev.braid.Plugin.Telephony1" => telephony_props = Some(props),
                    "dev.braid.Plugin.Connectivity1" => connectivity_props = Some(props),
                    _ => {}
                }
            }

            let Some(device) = device else {
                continue;
            };

            let battery = battery_props.map(|props| {
                (
                    prop::<i32>(props, "Charge").unwrap_or(-1),
                    prop::<bool>(props, "Charging").unwrap_or(false),
                )
            });

            devices.push(DeviceSummary {
                id: prop(device, "Id").unwrap_or_default(),
                name: prop(device, "Name").unwrap_or_default(),
                device_type: prop(device, "Type").unwrap_or_default(),
                icon_name: prop(device, "IconName").unwrap_or_default(),
                connected: prop(device, "Connected").unwrap_or(false),
                paired: prop(device, "Paired").unwrap_or(false),
                pair_state: prop(device, "PairState").unwrap_or_else(|| "unpaired".to_owned()),
                verification_key: prop(device, "VerificationKey").unwrap_or_default(),
                plugins: prop(device, "Plugins").unwrap_or_default(),
                battery,
                telephony_event: telephony_props
                    .and_then(|props| prop::<String>(props, "Event"))
                    .unwrap_or_default(),
                telephony_name: telephony_props
                    .and_then(|props| prop::<String>(props, "DisplayName"))
                    .unwrap_or_default(),
                telephony_address: telephony_props
                    .and_then(|props| prop::<String>(props, "Address"))
                    .unwrap_or_default(),
                network_type: connectivity_props
                    .and_then(|props| prop::<String>(props, "NetworkType"))
                    .unwrap_or_default(),
                signal_strength: connectivity_props
                    .and_then(|props| prop::<i32>(props, "SignalStrength"))
                    .unwrap_or(0),
                subscription_name: connectivity_props
                    .and_then(|props| prop::<String>(props, "SubscriptionName"))
                    .unwrap_or_default(),
            });
        }

        sort_devices(&mut devices);

        Ok(devices)
    }

    /// The device proxy for one id.
    pub async fn device(&self, device_id: &str) -> Result<DeviceProxy<'static>> {
        let path = names::device_path(device_id);

        DeviceProxy::builder(&self.connection)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .with_context(|| format!("device {device_id} is gone"))
    }

    /// Ask a device to pair.
    pub async fn pair(&self, device_id: &str) -> Result<()> {
        self.device(device_id).await?.pair().await?;

        Ok(())
    }

    /// Forget a pairing.
    pub async fn unpair(&self, device_id: &str) -> Result<()> {
        self.device(device_id).await?.unpair().await?;

        Ok(())
    }

    /// Accept a pairing request.
    pub async fn accept_pair(&self, device_id: &str) -> Result<()> {
        self.device(device_id).await?.accept_pair().await?;

        Ok(())
    }

    /// Refuse a pairing request.
    pub async fn reject_pair(&self, device_id: &str) -> Result<()> {
        self.device(device_id).await?.reject_pair().await?;

        Ok(())
    }

    /// Send a ping.
    pub async fn ping(&self, device_id: &str, message: &str) -> Result<()> {
        use braid_dbus::proxy::PingProxy;

        let path = names::device_path(device_id);
        let ping = PingProxy::builder(&self.connection).path(path).build().await?;
        ping.send(message).await?;

        Ok(())
    }

    /// Ring a phone.
    pub async fn ring(&self, device_id: &str, silent: bool) -> Result<()> {
        use braid_dbus::proxy::FindMyPhoneProxy;

        let path = names::device_path(device_id);
        let ring = FindMyPhoneProxy::builder(&self.connection).path(path).build().await?;
        ring.ring(silent).await?;

        Ok(())
    }

    /// Send files to a device.
    pub async fn share_files(&self, device_id: &str, uris: &[String]) -> Result<()> {
        use braid_dbus::proxy::ShareProxy;

        let path = names::device_path(device_id);
        let share = ShareProxy::builder(&self.connection).path(path).build().await?;
        let uris: Vec<&str> = uris.iter().map(String::as_str).collect();
        share.share_files(&uris).await?;

        Ok(())
    }

    /// Send text to a device.
    pub async fn share_text(&self, device_id: &str, text: &str) -> Result<()> {
        use braid_dbus::proxy::ShareProxy;

        let path = names::device_path(device_id);
        let share = ShareProxy::builder(&self.connection).path(path).build().await?;
        share.share_text(text).await?;

        Ok(())
    }

    /// Send a URL to a device.
    pub async fn share_url(&self, device_id: &str, url: &str) -> Result<()> {
        use braid_dbus::proxy::ShareProxy;

        let path = names::device_path(device_id);
        let share = ShareProxy::builder(&self.connection).path(path).build().await?;
        share.share_url(url).await?;

        Ok(())
    }

    /// The commands a phone offers: id to label.
    pub async fn phone_commands(&self, device_id: &str) -> Result<Vec<(String, String)>> {
        let commands = self.runcommand(device_id).await?.commands().await?;

        Ok(commands.into_iter().collect())
    }

    /// Ask a phone for its command list.
    pub async fn request_phone_commands(&self, device_id: &str) -> Result<()> {
        self.runcommand(device_id).await?.request_commands().await?;

        Ok(())
    }

    /// Run one of a phone's commands.
    pub async fn run_phone_command(&self, device_id: &str, key: &str) -> Result<()> {
        self.runcommand(device_id).await?.run(key).await?;

        Ok(())
    }

    /// Mount a phone's filesystem.
    pub async fn mount_sftp(&self, device_id: &str) -> Result<String> {
        let sftp = self.sftp(device_id).await?;
        sftp.mount().await?;

        Ok(sftp.uri().await.unwrap_or_default())
    }

    /// Whether a phone's filesystem is mounted, and where.
    pub async fn sftp_status(&self, device_id: &str) -> Result<SftpStatus> {
        let sftp = self.sftp(device_id).await?;
        let (mounted, uri, mount_point, folders) =
            tokio::join!(sftp.mounted(), sftp.uri(), sftp.mount_point(), sftp.folders());

        Ok(SftpStatus {
            mounted: mounted?,
            uri: uri.unwrap_or_default(),
            mount_point: mount_point.unwrap_or_default(),
            folders: folders.unwrap_or_default(),
        })
    }

    /// Unmount a phone's filesystem.
    pub async fn unmount_sftp(&self, device_id: &str) -> Result<()> {
        self.sftp(device_id).await?.unmount().await?;

        Ok(())
    }

    /// Send one remote-input event to a phone.
    pub async fn send_pointer(
        &self,
        device_id: &str,
        event: HashMap<String, OwnedVariant>,
    ) -> Result<()> {
        use braid_dbus::proxy::MousepadProxy;

        let path = names::device_path(device_id);
        MousepadProxy::builder(&self.connection)
            .path(path)
            .build()
            .await?
            .send_pointer(event)
            .await?;

        Ok(())
    }

    /// Send one printable character to a phone.
    pub async fn send_key(&self, device_id: &str, key: &str) -> Result<()> {
        let mut event = HashMap::new();
        event.insert("key".to_owned(), OwnedVariant::from(zbus::Str::from(key)));

        self.send_pointer(device_id, event).await
    }

    /// Send one KDE Connect special key code to a phone.
    pub async fn send_special_key(&self, device_id: &str, code: i64) -> Result<()> {
        let mut event = HashMap::new();
        event.insert("specialKey".to_owned(), OwnedVariant::from(code));

        self.send_pointer(device_id, event).await
    }

    /// Tell a phone whether the remote keyboard is open.
    pub async fn send_keyboard_state(&self, device_id: &str, open: bool) -> Result<()> {
        use braid_dbus::proxy::MousepadProxy;

        let path = names::device_path(device_id);
        MousepadProxy::builder(&self.connection)
            .path(path)
            .build()
            .await?
            .send_keyboard_state(open)
            .await?;

        Ok(())
    }

    /// The cached conversations for one device.
    pub async fn conversations(&self, device_id: &str) -> Result<Vec<ConversationInfo>> {
        let conversations = self.sms(device_id).await?.conversations().await?;

        Ok(conversations
            .iter()
            .map(|props| ConversationInfo {
                thread_id: prop(props, "thread_id").unwrap_or_default(),
                address: prop(props, "address").unwrap_or_default(),
                name: prop::<String>(props, "name").filter(|name| !name.is_empty()),
                last_message: prop(props, "last_message").unwrap_or_default(),
                last_date: prop(props, "last_date").unwrap_or_default(),
                unread: prop(props, "unread").unwrap_or_default(),
            })
            .collect())
    }

    /// Ask a phone for one thread's messages.
    pub async fn request_conversation(&self, device_id: &str, thread_id: &str) -> Result<()> {
        self.sms(device_id).await?.request_conversation(thread_id).await?;

        Ok(())
    }

    /// Ask a phone for its thread list.
    pub async fn request_threads(&self, device_id: &str) -> Result<()> {
        self.sms(device_id).await?.request_threads().await?;

        Ok(())
    }

    /// The cached messages in one thread, oldest first.
    ///
    /// The daemon keeps what it has seen, so a conversation is readable
    /// immediately and while the phone is offline. The phone is still asked
    /// for a fresh copy afterwards.
    pub async fn messages(&self, device_id: &str, thread_id: &str) -> Result<Vec<MessageInfo>> {
        let messages = self.sms(device_id).await?.messages(thread_id).await?;

        Ok(messages.iter().map(message_info).collect())
    }

    /// Clear the unread badge for one conversation.
    pub async fn mark_conversation_read(&self, device_id: &str, thread_id: &str) -> Result<()> {
        self.sms(device_id).await?.mark_read(thread_id).await?;

        Ok(())
    }

    /// The cached address book, for starting a new conversation.
    pub async fn contacts(&self, device_id: &str) -> Result<Vec<ContactInfo>> {
        let path = names::device_path(device_id);
        let contacts = braid_dbus::proxy::ContactsProxy::builder(&self.connection)
            .path(path)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;

        Ok(contacts
            .contacts()
            .await?
            .iter()
            .map(|props| ContactInfo {
                uid: prop(props, "uid").unwrap_or_default(),
                name: prop(props, "name").unwrap_or_default(),
                addresses: prop(props, "addresses").unwrap_or_default(),
            })
            .filter(|contact| !contact.addresses.is_empty())
            .collect())
    }

    /// Ask a phone for a fresh address book.
    pub async fn refresh_contacts(&self, device_id: &str) -> Result<()> {
        let path = names::device_path(device_id);
        braid_dbus::proxy::ContactsProxy::builder(&self.connection)
            .path(path)
            .build()
            .await?
            .refresh()
            .await?;

        Ok(())
    }

    /// Send an SMS.
    pub async fn send_sms(&self, device_id: &str, address: &str, body: &str) -> Result<()> {
        self.sms(device_id).await?.send(&[address], body, 0).await?;

        Ok(())
    }

    /// Follow the messages a phone reports, for as long as the receiver lives.
    pub async fn watch_messages(
        &self,
        device_id: &str,
    ) -> Result<AsyncRx<mpsc::List<Vec<MessageInfo>>>> {
        let sms = self.sms(device_id).await?;
        let mut stream = sms.receive_messages_received().await?;
        let (sender, receiver) = mpsc::unbounded_async();
        let sender = sender.into_async();

        tokio::spawn(async move {
            use futures::StreamExt;

            while let Some(signal) = stream.next().await {
                let Ok(args) = signal.args() else {
                    continue;
                };
                let messages: Vec<MessageInfo> = args.messages.iter().map(message_info).collect();

                if sender.send(messages).await.is_err() {
                    break;
                }
            }
        });

        Ok(receiver)
    }

    async fn sms(&self, device_id: &str) -> Result<SmsProxy<'static>> {
        let path = names::device_path(device_id);

        SmsProxy::builder(&self.connection).path(path).build().await.with_context(|| {
            format!("device {device_id} does not offer SMS (is the plugin enabled?)")
        })
    }

    async fn sftp(&self, device_id: &str) -> Result<SftpProxy<'static>> {
        let path = names::device_path(device_id);

        SftpProxy::builder(&self.connection).path(path).build().await.with_context(|| {
            format!("device {device_id} does not offer SFTP (is the plugin enabled?)")
        })
    }

    async fn runcommand(&self, device_id: &str) -> Result<RunCommandProxy<'static>> {
        let path = names::device_path(device_id);

        RunCommandProxy::builder(&self.connection).path(path).build().await.with_context(|| {
            format!("device {device_id} does not offer commands (is the plugin enabled?)")
        })
    }
}

/// Order devices the way every list shows them: paired devices first, then the
/// ones that still have to be paired. Within each half a live connection comes
/// before an idle one, and ties are broken by name.
///
/// Pairing outranks connectivity on purpose: a phone that is paired but asleep
/// is still the user's phone, while an unpaired stranger on the network is not.
fn sort_devices(devices: &mut [DeviceSummary]) {
    devices.sort_by(|left, right| {
        right
            .paired
            .cmp(&left.paired)
            .then_with(|| right.connected.cmp(&left.connected))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
}

/// Read one property out of a variant dictionary.
fn prop<T>(props: &HashMap<String, OwnedVariant>, key: &str) -> Option<T>
where
    T: TryFrom<OwnedVariant>,
{
    props.get(key).and_then(|value| T::try_from(value.clone()).ok())
}

/// Read one message out of a signal or method dictionary.
fn message_info(props: &HashMap<String, OwnedVariant>) -> MessageInfo {
    MessageInfo {
        id: prop(props, "id").unwrap_or_default(),
        thread_id: prop(props, "thread_id").unwrap_or_default(),
        address: prop(props, "address").unwrap_or_default(),
        body: prop(props, "body").unwrap_or_default(),
        date: prop(props, "date").unwrap_or_default(),
        sent: prop(props, "sent").unwrap_or_default(),
    }
}

/// Run a future on the application's Tokio runtime and hand its result to the
/// GTK main loop.
///
/// GTK objects are neither `Send` nor `Sync`, so the callback always runs on
/// the main thread: only the cheap `Send` result crosses the boundary.
pub fn spawn<F, T>(future: F, on_done: impl FnOnce(T) + 'static)
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (sender, receiver) = crossfire::oneshot::oneshot();

    crate::runtime().spawn(async move {
        sender.send(future.await);
    });

    glib::spawn_future_local(async move {
        if let Ok(value) = receiver.await {
            on_done(value);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> DeviceSummary {
        DeviceSummary {
            id: "0123456789abcdef0123456789abcdef".to_owned(),
            name: "Pixel".to_owned(),
            device_type: "phone".to_owned(),
            pair_state: "paired".to_owned(),
            paired: true,
            connected: true,
            ..DeviceSummary::default()
        }
    }

    #[test]
    fn status_shows_the_connection_and_the_charge() {
        let mut device = device();
        assert_eq!(device.status(), "Connected");

        device.battery = Some((55, false));
        assert_eq!(device.status(), "Connected · 55%");

        device.battery = Some((55, true));
        assert_eq!(device.status(), "Connected · 55% (charging)");

        device.connected = false;
        device.battery = None;
        assert_eq!(device.status(), "Paired, offline");
    }

    #[test]
    fn status_shows_the_cellular_network_when_reported() {
        let mut device = device();
        device.network_type = "LTE".into();
        device.signal_strength = 3;
        assert_eq!(device.status(), "Connected · LTE 3/4");

        // No report at all is not the same as a report of no signal.
        device.network_type.clear();
        device.signal_strength = 0;
        assert_eq!(device.status(), "Connected");
    }

    #[test]
    fn a_live_call_outranks_the_connection_state() {
        let mut device = device();

        device.telephony_event = "ringing".to_owned();
        device.telephony_name = "Alice".to_owned();
        assert_eq!(device.status(), "Connected · Incoming call · Alice");

        device.telephony_event = "talking".to_owned();
        device.telephony_name.clear();
        device.telephony_address = "+15550001".to_owned();
        assert_eq!(device.status(), "Connected · In call · +15550001");

        device.telephony_event = "missedCall".to_owned();
        assert_eq!(device.status(), "Connected", "a missed call is not a live call");
    }

    #[test]
    fn status_carries_the_pairing_key_while_pairing() {
        let mut device = device();
        device.paired = false;
        device.pair_state = "incoming".to_owned();
        device.verification_key = "6b848f3e".to_owned();

        assert_eq!(device.status(), "Pairing requested · key 6b848f3e");
        assert!(device.is_pairing());
        assert_eq!(device.pairing_key(), Some("6b848f3e"));

        device.pair_state = "requested".to_owned();
        assert_eq!(device.status(), "Pairing… · key 6b848f3e");
    }

    #[test]
    fn a_paired_device_has_no_key_to_show() {
        let device = device();

        assert_eq!(device.pairing_key(), None);
        assert!(!device.is_pairing());
        assert!(!device.status().contains("key"));
    }

    fn named(name: &str, paired: bool, connected: bool) -> DeviceSummary {
        DeviceSummary {
            id: name.to_lowercase(),
            name: name.to_owned(),
            paired,
            connected,
            ..DeviceSummary::default()
        }
    }

    #[test]
    fn paired_devices_come_before_unpaired_ones() {
        let mut devices = vec![
            named("Delta", false, false),
            named("Alpha", false, true),
            named("Zebra", true, false),
            named("beta", true, true),
        ];

        sort_devices(&mut devices);

        let order: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
        assert_eq!(order, ["beta", "Zebra", "Alpha", "Delta"]);
    }

    #[test]
    fn paired_and_connected_outranks_paired_and_offline() {
        let mut devices = vec![named("Sleepy", true, false), named("Awake", true, true)];

        sort_devices(&mut devices);

        assert_eq!(devices[0].name, "Awake");
    }
}
