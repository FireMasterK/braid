//! The objects braid exports on the session bus.
//!
//! [`install`] puts `dev.braid.Daemon1` and the `ObjectManager` on a
//! connection; [`run`] then follows the manager's event stream, creating and
//! removing one object tree per device and emitting the property changes and
//! signals declared in `data/dev.braid.Daemon.xml`.
//!
//! The objects read from [`DaemonState`], a mirror kept in step with the
//! manager. That keeps every property getter cheap and synchronous from the
//! bus's point of view: reading `Battery1.Charge` never blocks on a phone.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use anyhow::{Context, Result, bail};
use braid_core::plugin::Plugin;
use braid_core::plugins::battery::BatteryPlugin;
use braid_core::plugins::clipboard::ClipboardPlugin;
use braid_core::plugins::connectivity::ConnectivityPlugin;
use braid_core::plugins::contacts::ContactsPlugin;
use braid_core::plugins::digitizer::{DigitizerPlugin, Surface};
use braid_core::plugins::findmyphone::FindMyPhonePlugin;
use braid_core::plugins::lock::LockPlugin;
use braid_core::plugins::mpris::MprisPlugin;
use braid_core::plugins::notification::NotificationPlugin;
use braid_core::plugins::runcommand::RunCommandPlugin;
use braid_core::plugins::sftp::SftpPlugin;
use braid_core::plugins::shareinput::ShareInputPlugin;
use braid_core::plugins::sms::SmsPlugin;
use braid_core::plugins::systemvolume::SystemVolumePlugin;
use braid_core::plugins::telephony::TelephonyPlugin;
use braid_core::plugins::virtualmonitor::VirtualMonitorPlugin;
use braid_core::{
    CallPolicies, ClipboardConfig, ClipboardContent, DeviceSnapshot, LocalCommand, ManagerCommand,
    ManagerEvent, ManagerHandle, PluginContext, RemoteDevice, TelephonyConfig, VolumeAction,
};
use braid_desktop::MirroredNotification;
use braid_proto::{MprisAction, MprisRequest, now_ms};
use tokio::sync::broadcast::error::RecvError;
use zbus::object_server::ObjectServer;
use zbus::{Connection, fdo};
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use crate::names;
use crate::types::{self, Properties};

/// How long a `Broadcast` with no address waits before letting the periodic
/// announcements do the work anyway.
const DEFAULT_DISCOVERY_PORT: u16 = braid_core::config::DISCOVERY_PORT;

/// What braid last heard from a phone's battery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryView {
    /// Charge percentage, or `-1` before the first report.
    pub charge: i32,
    /// Whether the phone is charging.
    pub charging: bool,
    /// The `thresholdEvent` field of the last report.
    pub threshold_event: i32,
}

impl Default for BatteryView {
    fn default() -> Self {
        Self { charge: -1, charging: false, threshold_event: 0 }
    }
}

/// What braid last heard about a phone's cellular connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectivityView {
    /// Radio access technology.
    pub network_type: String,
    /// Signal strength percentage.
    pub signal_strength: i32,
    /// Carrier name.
    pub subscription_name: String,
}

/// What braid last heard about a peer's screen lock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LockView {
    /// Whether the peer's screen is locked.
    pub locked: bool,
    /// Whether the peer has reported a state at all.
    pub known: bool,
}

/// The last telephony event a phone reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TelephonyView {
    /// `ringing`, `talking`, `missedCall`, …
    pub event: String,
    /// The caller's display name.
    pub display_name: String,
    /// The caller's number, which is all a phone sends for an unknown contact.
    pub address: String,
    /// Base64 PNG of the caller's photo, when the phone sent one.
    pub thumbnail: String,
}

/// Everything the bus exposes about one device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceView {
    /// Device id.
    pub id: String,
    /// Device name.
    pub name: String,
    /// Device type.
    pub device_type: String,
    /// Icon name.
    pub icon_name: String,
    /// Whether a connection is live.
    pub connected: bool,
    /// Whether the devices are paired.
    pub paired: bool,
    /// `unpaired`, `requested`, `incoming` or `paired`.
    pub pair_state: String,
    /// The pairing key, while one is in flight.
    pub verification_key: String,
    /// Where the device was last reachable.
    pub host: String,
    /// A description of the connection's encryption.
    pub encryption_info: String,
    /// Capabilities the peer advertised.
    pub incoming_capabilities: Vec<String>,
    /// Capabilities braid advertised.
    pub outgoing_capabilities: Vec<String>,
    /// Enabled plugins.
    pub plugins: Vec<String>,
    /// Battery.
    pub battery: BatteryView,
    /// Cellular status.
    pub connectivity: ConnectivityView,
    /// Screen lock state.
    pub lock: LockView,
    /// Telephony.
    pub telephony: TelephonyView,
    /// The keyboard state braid last announced to the phone.
    pub keyboard_state: bool,
}

impl DeviceView {
    /// The properties a change in `previous` makes visible on the bus.
    fn changed_from(&self, previous: &Self) -> Properties {
        let mut changed = Properties::new();
        let mut put = |name: &str, differs: bool, value: OwnedVariant| {
            if differs {
                changed.insert(name.to_owned(), value);
            }
        };
        put("Name", self.name != previous.name, types::text(&self.name));
        put("Type", self.device_type != previous.device_type, types::text(&self.device_type));
        put("IconName", self.icon_name != previous.icon_name, types::text(&self.icon_name));
        put("Connected", self.connected != previous.connected, self.connected.into());
        put("Paired", self.paired != previous.paired, self.paired.into());
        put("PairState", self.pair_state != previous.pair_state, types::text(&self.pair_state));
        put(
            "VerificationKey",
            self.verification_key != previous.verification_key,
            types::text(&self.verification_key),
        );
        put("Host", self.host != previous.host, types::text(&self.host));
        put(
            "EncryptionInfo",
            self.encryption_info != previous.encryption_info,
            types::text(&self.encryption_info),
        );
        put(
            "IncomingCapabilities",
            self.incoming_capabilities != previous.incoming_capabilities,
            types::owned(self.incoming_capabilities.clone()),
        );
        put(
            "OutgoingCapabilities",
            self.outgoing_capabilities != previous.outgoing_capabilities,
            types::owned(self.outgoing_capabilities.clone()),
        );
        put("Plugins", self.plugins != previous.plugins, types::owned(self.plugins.clone()));
        changed
    }

    /// The battery properties a change makes visible.
    fn battery_changed(&self, previous: &Self) -> Properties {
        let mut changed = Properties::new();
        if self.battery != previous.battery {
            changed.insert("Charge".into(), self.battery.charge.into());
            changed.insert("Charging".into(), self.battery.charging.into());
            changed.insert("ThresholdEvent".into(), self.battery.threshold_event.into());
        }
        changed
    }

    /// The connectivity properties a change makes visible.
    fn connectivity_changed(&self, previous: &Self) -> Properties {
        let mut changed = Properties::new();
        if self.connectivity != previous.connectivity {
            changed.insert("NetworkType".into(), types::text(&self.connectivity.network_type));
            changed.insert("SignalStrength".into(), self.connectivity.signal_strength.into());
            changed.insert(
                "SubscriptionName".into(),
                types::text(&self.connectivity.subscription_name),
            );
        }
        changed
    }

    /// The lock properties a change makes visible.
    fn lock_changed(&self, previous: &Self) -> Properties {
        let mut changed = Properties::new();
        if self.lock != previous.lock {
            changed.insert("Locked".into(), self.lock.locked.into());
            changed.insert("LockStateKnown".into(), self.lock.known.into());
        }
        changed
    }

    /// The telephony properties a change makes visible.
    fn telephony_changed(&self, previous: &Self) -> Properties {
        let mut changed = Properties::new();
        if self.telephony != previous.telephony {
            changed.insert("Event".into(), types::text(&self.telephony.event));
            changed.insert("DisplayName".into(), types::text(&self.telephony.display_name));
            changed.insert("Address".into(), types::text(&self.telephony.address));
            changed.insert("Thumbnail".into(), types::text(&self.telephony.thumbnail));
        }
        changed
    }
}

/// The daemon's view of the world, as the bus objects read it.
pub struct DaemonState {
    handle: ManagerHandle,
    views: tokio::sync::RwLock<HashMap<String, DeviceView>>,
    local_name: tokio::sync::RwLock<String>,
    discoverable: AtomicBool,
    clipboard_timestamp: AtomicI64,
}

impl std::fmt::Debug for DaemonState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonState").field("local_name", &self.local_name).finish_non_exhaustive()
    }
}

impl DaemonState {
    /// Wrap a manager handle, starting from its configuration.
    pub fn new(handle: ManagerHandle) -> Arc<Self> {
        let local_name = handle.config().device.name.clone();
        let discoverable = handle.config().discoverable;
        Arc::new(Self {
            handle,
            views: tokio::sync::RwLock::new(HashMap::new()),
            local_name: tokio::sync::RwLock::new(local_name),
            discoverable: AtomicBool::new(discoverable),
            clipboard_timestamp: AtomicI64::new(0),
        })
    }

    /// The manager behind the bus objects.
    pub fn handle(&self) -> &ManagerHandle {
        &self.handle
    }

    /// This installation's device id.
    pub fn device_id(&self) -> String {
        self.handle.config().device.id.clone()
    }

    /// This installation's device type.
    pub fn device_type(&self) -> String {
        self.handle.config().device.kind.as_str().to_string()
    }

    /// The name peers see, which `SetName` changes.
    pub async fn local_name(&self) -> String {
        self.local_name.read().await.clone()
    }

    /// Rename this device and remember it for the next start.
    pub async fn set_local_name(&self, name: &str) -> Result<()> {
        if !braid_proto::validate_device_name(name) {
            bail!("{name:?} is not a usable device name");
        }
        self.update_config(|config| config.device.name = name.to_owned())
            .await
            .context("saving the device name")?;
        *self.local_name.write().await = name.to_owned();
        // The transport announces the identity it was started with, so peers
        // see the new name when they next connect. The property is what the
        // UI and the extension read, so they update immediately.
        Ok(())
    }

    /// Whether braid is announcing itself.
    pub fn discoverable(&self) -> bool {
        self.discoverable.load(Ordering::Relaxed)
    }

    /// Turn announcements on or off, remembering the choice.
    pub async fn set_discoverable(&self, discoverable: bool) -> Result<()> {
        self.update_config(|config| config.discoverable = discoverable)
            .await
            .context("saving the discovery setting")?;
        self.discoverable.store(discoverable, Ordering::Relaxed);
        self.handle.command(ManagerCommand::SetDiscoverable(discoverable)).await?;
        Ok(())
    }

    /// When the local clipboard was last published, in milliseconds.
    pub fn clipboard_timestamp(&self) -> i64 {
        self.clipboard_timestamp.load(Ordering::Relaxed)
    }

    /// How clipboard text is shared with phones.
    pub fn clipboard_config(&self) -> ClipboardConfig {
        self.handle.services().clipboard_config()
    }

    /// Change the clipboard sharing policy, remembering the choice.
    ///
    /// Open connections read the policy through the shared services, so a
    /// switch flipped while a phone is connected applies immediately.
    pub async fn set_clipboard_config(
        &self,
        change: impl FnOnce(&mut ClipboardConfig),
    ) -> Result<()> {
        let mut updated = self.clipboard_config();
        change(&mut updated);
        self.update_config(|config| config.clipboard = updated.clone())
            .await
            .context("saving the clipboard setting")?;
        self.handle.services().set_clipboard_config(updated);
        Ok(())
    }

    /// Apply a change to the configuration file.
    ///
    /// The manager keeps the configuration it started with, so its copy cannot
    /// be the base for a write: two switches flipped in a row would otherwise
    /// undo each other. The daemon is the only writer, so rereading the file is
    /// both cheap and authoritative.
    async fn update_config(&self, change: impl FnOnce(&mut braid_core::Config)) -> Result<()> {
        let dir = self.handle.config().config_dir.clone();
        let mut config = braid_core::Config::load_or_create_in(dir)
            .await
            .context("reloading the configuration")?;
        change(&mut config);
        config.save().await
    }

    /// Every device's call policy.
    pub fn call_policies(&self) -> CallPolicies {
        self.handle.services().call_policies()
    }

    /// The call policy one phone follows, whether it has an override or not.
    pub fn call_policy(&self, device_id: &str) -> TelephonyConfig {
        self.handle.services().call_policy(device_id)
    }

    /// Whether one phone has a policy of its own.
    pub fn has_call_policy_override(&self, device_id: &str) -> bool {
        self.call_policies().override_for(device_id).is_some()
    }

    /// Change the default call policy, applied to phones without an override.
    ///
    /// A call in progress reads the policy through the shared services, so the
    /// change reaches it without reconnecting.
    pub async fn set_default_call_policy(
        &self,
        change: impl FnOnce(&mut TelephonyConfig),
    ) -> Result<()> {
        let mut updated = self.call_policies().global().clone();
        change(&mut updated);
        self.update_config(|config| config.set_call_policy(updated.clone()))
            .await
            .context("saving the call policy")?;
        self.handle.services().set_default_call_policy(updated);
        Ok(())
    }

    /// Give one phone its own call policy.
    pub async fn set_call_policy_for(
        &self,
        device_id: &str,
        change: impl FnOnce(&mut TelephonyConfig),
    ) -> Result<()> {
        let mut updated = self.call_policy(device_id);
        change(&mut updated);
        let device = device_id.to_owned();
        self.update_config(|config| config.set_call_policy_for(&device, Some(updated.clone())))
            .await
            .context("saving the call policy")?;
        self.handle.services().set_call_policy_for(device_id, Some(updated));
        Ok(())
    }

    /// Drop one phone's policy and follow the default again.
    pub async fn reset_call_policy_for(&self, device_id: &str) -> Result<()> {
        let device = device_id.to_owned();
        self.update_config(|config| config.set_call_policy_for(&device, None))
            .await
            .context("removing the call policy")?;
        self.handle.services().set_call_policy_for(device_id, None);
        Ok(())
    }

    /// Record that the local clipboard was published.
    pub fn touch_clipboard(&self) -> i64 {
        let stamp = now_ms();
        self.clipboard_timestamp.store(stamp, Ordering::Relaxed);
        stamp
    }

    /// One device's mirror.
    pub async fn view(&self, device_id: &str) -> Option<DeviceView> {
        self.views.read().await.get(device_id).cloned()
    }

    /// Every device path, as `Daemon1.Devices` reports them.
    pub async fn paths(&self) -> Vec<OwnedObjectPath> {
        self.views
            .read()
            .await
            .keys()
            .filter_map(|id| OwnedObjectPath::try_from(names::device_path(id)).ok())
            .collect()
    }

    /// The plugin context for a device, for calls made outside a session.
    pub async fn context(&self, device_id: &str) -> Result<PluginContext> {
        self.handle.context(device_id).await
    }

    /// A registered plugin, or an error naming the reason it is unavailable.
    pub fn plugin<T: Plugin + 'static>(&self, id: &str) -> Result<Arc<T>> {
        self.handle.registry().get::<T>(id).with_context(|| format!("the {id} plugin is disabled"))
    }

    /// Send a manager command, mapping failures to a D-Bus error.
    pub async fn command(&self, command: ManagerCommand) -> fdo::Result<()> {
        self.handle.command(command).await.map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Turn a plugin on or off, persisting the choice.
    pub async fn set_plugin_enabled(&self, plugin: &str, enabled: bool) -> Result<()> {
        if !self.handle.registry().set_enabled(plugin, enabled) {
            bail!("unknown plugin {plugin}");
        }
        self.update_config(|config| config.set_plugin_enabled(plugin, enabled))
            .await
            .context("saving the plugin setting")?;
        Ok(())
    }

    /// Rebuild one device's mirror from a snapshot.
    ///
    /// Fields that only a live connection knows (host, certificate) are
    /// refreshed from the device, and the plugin state carried by events is
    /// carried over.
    pub async fn refresh(&self, snapshot: &DeviceSnapshot) -> DeviceView {
        let previous = self.view(&snapshot.id).await.unwrap_or_default();
        let mut view = DeviceView {
            id: snapshot.id.clone(),
            name: snapshot.name.clone(),
            device_type: snapshot.device_type.clone(),
            icon_name: types::icon_name(&snapshot.device_type).to_owned(),
            connected: snapshot.state != "disconnected",
            paired: snapshot.paired,
            pair_state: previous.pair_state,
            verification_key: snapshot.verification_key.clone().unwrap_or_default(),
            host: previous.host,
            encryption_info: previous.encryption_info,
            incoming_capabilities: snapshot.capabilities.clone(),
            outgoing_capabilities: previous.outgoing_capabilities,
            plugins: previous.plugins,
            battery: previous.battery,
            connectivity: previous.connectivity,
            lock: previous.lock,
            telephony: previous.telephony,
            keyboard_state: previous.keyboard_state,
        };

        if let Some(device) = self.handle.device(&snapshot.id).await {
            view.pair_state = device.pairing().await.as_str().to_owned();
            view.host =
                device.address().await.map(|address| address.to_string()).unwrap_or_default();
            view.encryption_info = encryption_info(&device).await;
        }
        let (_, outgoing) = self.handle.registry().capabilities();
        view.outgoing_capabilities = outgoing;
        view.plugins = self
            .handle
            .registry()
            .ids()
            .into_iter()
            .filter(|id| self.handle.registry().is_enabled(id))
            .map(str::to_owned)
            .collect();

        self.views.write().await.insert(view.id.clone(), view.clone());
        view
    }

    /// Fold an event that carries state the snapshots do not into the mirror.
    ///
    /// Returns the device it touched, so the caller can emit the matching
    /// property change.
    async fn apply(&self, event: &ManagerEvent) -> Option<(String, DeviceView, DeviceView)> {
        let mut views = self.views.write().await;
        match event {
            ManagerEvent::Battery { device_id, charge, charging, threshold } => {
                let view = views.get_mut(device_id)?;
                let previous = view.clone();
                view.battery = BatteryView {
                    charge: i32::try_from(*charge).unwrap_or(-1),
                    charging: *charging,
                    threshold_event: i32::try_from(*threshold).unwrap_or(0),
                };
                Some((device_id.clone(), previous, view.clone()))
            }
            ManagerEvent::Connectivity { device_id, name, network_type, signal_strength } => {
                let view = views.get_mut(device_id)?;
                let previous = view.clone();
                view.connectivity = ConnectivityView {
                    network_type: network_type.clone(),
                    signal_strength: i32::try_from(*signal_strength).unwrap_or(0),
                    subscription_name: name.clone(),
                };
                Some((device_id.clone(), previous, view.clone()))
            }
            ManagerEvent::Lock { device_id, locked } => {
                let view = views.get_mut(device_id)?;
                let previous = view.clone();
                view.lock = LockView { locked: *locked, known: true };
                Some((device_id.clone(), previous, view.clone()))
            }
            ManagerEvent::Telephony {
                device_id, event, address, display_name, thumbnail, ..
            } => {
                let view = views.get_mut(device_id)?;
                let previous = view.clone();
                view.telephony = TelephonyView {
                    event: event.clone(),
                    display_name: display_name.clone(),
                    address: address.clone(),
                    thumbnail: thumbnail.clone(),
                };
                Some((device_id.clone(), previous, view.clone()))
            }
            _ => None,
        }
    }

    /// Forget a device the manager dropped.
    async fn forget(&self, device_id: &str) {
        self.views.write().await.remove(device_id);
    }
}

/// A short description of how a connection is protected.
async fn encryption_info(device: &Arc<RemoteDevice>) -> String {
    let certificate = device.certificate().await;
    if certificate.pem.is_empty() {
        return String::new();
    }
    if certificate.fingerprint.is_empty() {
        return "TLS".to_owned();
    }
    format!("TLS, certificate {}", certificate.fingerprint)
}

/// Emit `PropertiesChanged` for one interface.
async fn properties_changed(
    connection: &Connection,
    path: &str,
    interface: &str,
    changed: Properties,
) -> Result<()> {
    if changed.is_empty() {
        return Ok(());
    }
    let body: HashMap<&str, Variant<'_>> =
        changed.iter().map(|(name, value)| (name.as_str(), value.clone().into())).collect();
    connection
        .emit_signal(
            None::<&str>,
            path,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(interface, body, Vec::<&str>::new()),
        )
        .await?;
    Ok(())
}

/// Emit one of braid's own signals.
async fn emit(
    connection: &Connection,
    device_id: &str,
    interface: &str,
    signal: &str,
    body: &(impl serde::Serialize + zbus::DynamicType),
) -> Result<()> {
    connection
        .emit_signal(None::<&str>, names::device_path(device_id), interface, signal, body)
        .await?;
    Ok(())
}

/// Put the daemon and its object manager on a connection.
pub async fn install(connection: &Connection, state: Arc<DaemonState>) -> Result<()> {
    connection
        .object_server()
        .at(names::DAEMON_PATH, DaemonService { state: state.clone() })
        .await?;
    connection.object_server().at(names::DAEMON_PATH, AudioService::new(state.clone())).await?;
    // Registering the manager last means the daemon object is already there,
    // so zbus announces it in the initial `InterfacesAdded`.
    connection.object_server().at(names::OBJECT_PATH_ROOT, fdo::ObjectManager).await?;
    Ok(())
}

/// Follow the manager's events, keeping the object tree and its properties in
/// step, until the manager stops.
pub async fn run(connection: Connection, state: Arc<DaemonState>) -> Result<()> {
    let mut events = state.handle().subscribe();
    // Subscribing only delivers events from now on. Export the paired devices
    // the manager already loaded at startup as well, so known phones are
    // visible before they next connect.
    for snapshot in state.handle().snapshots().await {
        if let Err(error) =
            handle_event(&connection, &state, ManagerEvent::DeviceAdded(snapshot)).await
        {
            tracing::warn!(%error, "exporting a remembered device failed");
        }
    }
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "the bus lost track of some manager events");
                continue;
            }
            Err(RecvError::Closed) => break,
        };
        if let Err(error) = handle_event(&connection, &state, event).await {
            tracing::warn!(%error, "updating the bus failed");
        }
    }
    Ok(())
}

async fn handle_event(
    connection: &Connection,
    state: &Arc<DaemonState>,
    event: ManagerEvent,
) -> Result<()> {
    match event {
        ManagerEvent::DeviceAdded(snapshot) | ManagerEvent::DeviceChanged(snapshot) => {
            // The manager announces itself first so listeners can tell the
            // local device apart; it does not get an object.
            if snapshot.id == state.device_id() || snapshot.state == "local" {
                return Ok(());
            }
            let previous = state.view(&snapshot.id).await;
            let view = state.refresh(&snapshot).await;
            let path = names::device_path(&view.id);
            if previous.is_none() {
                serve_device(connection.object_server(), state, &view.id).await?;
                tracing::debug!(device = %view.id, "exported a device");
                return Ok(());
            }
            let previous = previous.unwrap_or_default();
            properties_changed(
                connection,
                &path,
                names::DEVICE_INTERFACE,
                view.changed_from(&previous),
            )
            .await?;
            properties_changed(
                connection,
                &path,
                names::plugin_interface("battery").expect("battery has an interface"),
                view.battery_changed(&previous),
            )
            .await?;
            properties_changed(
                connection,
                &path,
                names::plugin_interface("connectivity_report")
                    .expect("connectivity has an interface"),
                view.connectivity_changed(&previous),
            )
            .await?;
            properties_changed(
                connection,
                &path,
                names::plugin_interface("telephony").expect("telephony has an interface"),
                view.telephony_changed(&previous),
            )
            .await
        }
        ManagerEvent::DeviceRemoved(device_id) => {
            state.forget(&device_id).await;
            remove_device(connection.object_server(), &device_id).await;
            tracing::debug!(device = %device_id, "withdrew a device");
            Ok(())
        }
        ManagerEvent::Disconnected { device_id } => {
            let Some(snapshot) = state.handle().snapshot(&device_id).await else {
                return Ok(());
            };
            let previous = state.view(&device_id).await.unwrap_or_default();
            let view = state.refresh(&snapshot).await;
            properties_changed(
                connection,
                &names::device_path(&device_id),
                names::DEVICE_INTERFACE,
                view.changed_from(&previous),
            )
            .await
        }
        ManagerEvent::PairRequested { device_id, .. }
        | ManagerEvent::PairingFinished { device_id, .. }
        | ManagerEvent::Unpaired { device_id } => {
            let Some(snapshot) = state.handle().snapshot(&device_id).await else {
                return Ok(());
            };
            let previous = state.view(&device_id).await.unwrap_or_default();
            let view = state.refresh(&snapshot).await;
            properties_changed(
                connection,
                &names::device_path(&device_id),
                names::DEVICE_INTERFACE,
                view.changed_from(&previous),
            )
            .await
        }
        ManagerEvent::Battery { .. }
        | ManagerEvent::Connectivity { .. }
        | ManagerEvent::Lock { .. }
        | ManagerEvent::Telephony { .. } => {
            let Some((device_id, previous, view)) = state.apply(&event).await else {
                return Ok(());
            };
            let path = names::device_path(&device_id);
            match event {
                ManagerEvent::Battery { .. } => {
                    properties_changed(
                        connection,
                        &path,
                        names::plugin_interface("battery").expect("battery has an interface"),
                        view.battery_changed(&previous),
                    )
                    .await
                }
                ManagerEvent::Connectivity { .. } => {
                    properties_changed(
                        connection,
                        &path,
                        names::plugin_interface("connectivity_report")
                            .expect("connectivity has an interface"),
                        view.connectivity_changed(&previous),
                    )
                    .await
                }
                ManagerEvent::Lock { .. } => {
                    properties_changed(
                        connection,
                        &path,
                        names::plugin_interface("lock").expect("lock has an interface"),
                        view.lock_changed(&previous),
                    )
                    .await
                }
                _ => {
                    properties_changed(
                        connection,
                        &path,
                        names::plugin_interface("telephony").expect("telephony has an interface"),
                        view.telephony_changed(&previous),
                    )
                    .await
                }
            }
        }
        ManagerEvent::RunCommandChanged { device_id } => {
            let runs = match state.plugin::<RunCommandPlugin>("runcommand") {
                Ok(plugin) => plugin.runs(&device_id).await,
                Err(_) => Vec::new(),
            };
            let output: Vec<Properties> = runs.iter().map(types::run_properties).collect();
            emit(
                connection,
                &device_id,
                names::plugin_interface("runcommand").expect("runcommand has an interface"),
                "OutputChanged",
                &(output,),
            )
            .await
        }
        ManagerEvent::MprisChanged { device_id } => {
            let Some(plugin) = state.plugin::<MprisPlugin>("mpris").ok() else {
                return Ok(());
            };
            let players = plugin.players(&device_id).await;
            let mut changed = Properties::new();
            changed.insert("Players".into(), types::owned(players));
            properties_changed(
                connection,
                &names::device_path(&device_id),
                names::plugin_interface("mpris").expect("mpris has an interface"),
                changed,
            )
            .await
        }
        ManagerEvent::SystemVolumeChanged { device_id } => {
            let Some(plugin) = state.plugin::<SystemVolumePlugin>("systemvolume").ok() else {
                return Ok(());
            };
            let sinks = plugin.remote_sinks(&device_id).await;
            let mut changed = Properties::new();
            changed.insert(
                "Sinks".into(),
                types::owned(
                    sinks.iter().map(types::remote_sink_properties).collect::<Vec<Properties>>(),
                ),
            );
            properties_changed(
                connection,
                &names::device_path(&device_id),
                names::plugin_interface("systemvolume").expect("systemvolume has an interface"),
                changed,
            )
            .await
        }
        ManagerEvent::SftpReady { device_id, .. } | ManagerEvent::SftpRemoved { device_id } => {
            let changed = sftp_properties(state, &device_id).await;
            properties_changed(
                connection,
                &names::device_path(&device_id),
                names::plugin_interface("sftp").expect("sftp has an interface"),
                changed,
            )
            .await
        }
        ManagerEvent::Sms { device_id, message } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("sms").expect("sms has an interface"),
                "MessagesReceived",
                &(vec![types::message_properties(&message)],),
            )
            .await
        }
        ManagerEvent::SmsAttachment { device_id, unique_identifier, filename, path, size } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("sms").expect("sms has an interface"),
                "AttachmentReceived",
                &(unique_identifier, filename, path, size),
            )
            .await
        }
        ManagerEvent::TransferProgress {
            device_id,
            uuid,
            filename,
            bytes,
            total,
            sent,
            completed,
        } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("share").expect("share has an interface"),
                "TransferProgress",
                &(uuid, filename, bytes, total, sent, completed),
            )
            .await
        }
        ManagerEvent::Error { device_id, message } => {
            tracing::debug!(?device_id, %message, "the manager reported an error");
            Ok(())
        }
        ManagerEvent::FileReceived { device_id, path } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("share").expect("share has an interface"),
                "FileReceived",
                &(path.to_string_lossy().into_owned(),),
            )
            .await
        }
        ManagerEvent::Notification { .. }
        | ManagerEvent::NotificationClosed { .. }
        | ManagerEvent::Share { .. } => Ok(()),
        ManagerEvent::ShareInputRequested { device_id, exit_edge, delta_x, delta_y } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("shareinputdevices")
                    .expect("shareinputdevices has an interface"),
                "InputRequested",
                &(exit_edge, delta_x, delta_y),
            )
            .await
        }
        ManagerEvent::ShareInputReleased { device_id, delta_x, delta_y } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("shareinputdevices")
                    .expect("shareinputdevices has an interface"),
                "InputReleased",
                &(delta_x, delta_y),
            )
            .await
        }
        ManagerEvent::DigitizerSession { device_id, active, width, height } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("digitizer").expect("digitizer has an interface"),
                "SessionChanged",
                &(active, width, height),
            )
            .await
        }
        ManagerEvent::DigitizerEvent { device_id, active, touching, tool, x, y, pressure } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("digitizer").expect("digitizer has an interface"),
                "Pen",
                &(active, touching, tool.clone(), x, y, pressure),
            )
            .await
        }
        ManagerEvent::VirtualMonitor {
            device_id,
            resolutions,
            supports_rdp,
            supports_virt_mon,
            failed,
        } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("virtualmonitor").expect("virtualmonitor has an interface"),
                "CapabilitiesChanged",
                &(
                    resolutions.clone(),
                    supports_rdp,
                    supports_virt_mon,
                    failed.clone().unwrap_or_default(),
                ),
            )
            .await
        }
        ManagerEvent::ShareBatch { device_id, number_of_files, total_payload_size } => {
            emit(
                connection,
                &device_id,
                names::plugin_interface("share").expect("share has an interface"),
                "BatchReceived",
                &(number_of_files, total_payload_size),
            )
            .await
        }
    }
}

/// The SFTP properties, read from the plugin so they cannot drift.
async fn sftp_properties(state: &Arc<DaemonState>, device_id: &str) -> Properties {
    let mut changed = Properties::new();
    let mount: Option<braid_core::plugins::sftp::Mount> = match state.plugin::<SftpPlugin>("sftp") {
        Ok(plugin) => plugin.mounted(device_id).await,
        Err(_) => None,
    };
    match mount {
        Some(mount) => {
            changed.insert("Mounted".into(), true.into());
            let mount_point = mount.path.to_string_lossy().into_owned();
            changed.insert("MountPoint".into(), types::text(&mount_point));
            changed.insert("Uri".into(), types::text(&mount.uri));
            let folders: Vec<(String, String)> = mount
                .folders
                .iter()
                .map(|folder| (folder.name.clone(), folder.path.to_string_lossy().into_owned()))
                .collect();
            changed.insert("Folders".into(), types::owned(folders));
        }
        None => {
            changed.insert("Mounted".into(), false.into());
            changed.insert("MountPoint".into(), types::text(""));
            changed.insert("Uri".into(), types::text(""));
            changed.insert("Folders".into(), types::owned(Vec::<(String, String)>::new()));
        }
    }
    changed
}

/// Register every interface a device object carries.
async fn serve_device(
    server: &ObjectServer,
    state: &Arc<DaemonState>,
    device_id: &str,
) -> Result<()> {
    let path = names::device_path(device_id);
    let id = device_id.to_owned();
    server.at(path.as_str(), DeviceService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), PingService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), BatteryService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), ShareService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), ShareInputDevicesService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), DigitizerService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), VirtualMonitorService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), ClipboardService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), NotificationsService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), FindMyPhoneService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), LockService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), MprisService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), RunCommandService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), SystemVolumeService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), ConnectivityService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), MousepadService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), SftpService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), ContactsService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), SmsService::new(state.clone(), id.clone())).await?;
    server.at(path.as_str(), TelephonyService::new(state.clone(), id.clone())).await?;
    Ok(())
}

/// Unregister every interface a device object carries.
async fn remove_device(server: &ObjectServer, device_id: &str) {
    let path = names::device_path(device_id);
    let mut interfaces = vec![names::DEVICE_INTERFACE];
    for plugin in [
        "ping",
        "battery",
        "share",
        "shareinputdevices",
        "clipboard",
        "notification",
        "findmyphone",
        "lock",
        "mpris",
        "runcommand",
        "systemvolume",
        "connectivity_report",
        "mousepad",
        "sftp",
        "contacts",
        "sms",
        "telephony",
    ] {
        if let Some(interface) = names::plugin_interface(plugin) {
            interfaces.push(interface);
        }
    }
    let mut names_vec: Vec<&str> = interfaces.clone();
    names_vec.sort_unstable();
    names_vec.dedup();
    for interface in names_vec {
        let Ok(name) = zbus::names::InterfaceName::try_from(interface.to_owned()) else {
            continue;
        };
        if let Err(error) = server.remove_named(path.as_str(), name).await {
            tracing::trace!(%interface, %error, "an interface was already gone");
        }
    }
}

/// Every plugin object shares these two fields.
macro_rules! plugin_object {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone)]
        pub struct $name {
            state: Arc<DaemonState>,
            device_id: String,
        }

        impl $name {
            fn new(state: Arc<DaemonState>, device_id: String) -> Self {
                Self { state, device_id }
            }
        }
    };
}

/// `dev.braid.Daemon1`.
#[derive(Debug, Clone)]
pub struct DaemonService {
    state: Arc<DaemonState>,
}

#[zbus::interface(name = "dev.braid.Daemon1")]
impl DaemonService {
    /// This installation's device id.
    #[zbus(property)]
    async fn id(&self) -> String {
        self.state.device_id()
    }

    /// The name peers see.
    #[zbus(property)]
    async fn name(&self) -> String {
        self.state.local_name().await
    }

    /// Rename this device.
    #[zbus(property)]
    async fn set_name(&self, name: String) -> fdo::Result<()> {
        self.state
            .set_local_name(&name)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// This installation's device type.
    #[zbus(property, name = "Type")]
    fn device_type(&self) -> String {
        self.state.device_type()
    }

    /// Whether braid announces itself.
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        self.state.discoverable()
    }

    /// Turn announcements on or off.
    #[zbus(property)]
    async fn set_discoverable(&self, discoverable: bool) -> fdo::Result<()> {
        self.state
            .set_discoverable(discoverable)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Whether text copied on this desktop is shared with phones.
    #[zbus(property)]
    fn clipboard_send(&self) -> bool {
        self.state.clipboard_config().send
    }

    /// Turn sharing copied text on or off.
    #[zbus(property)]
    async fn set_clipboard_send(&self, send: bool) -> fdo::Result<()> {
        self.state
            .set_clipboard_config(|config| config.send = send)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Whether text a phone copied is put on this desktop's clipboard.
    #[zbus(property)]
    fn clipboard_receive(&self) -> bool {
        self.state.clipboard_config().receive
    }

    /// Turn receiving copied text on or off.
    #[zbus(property)]
    async fn set_clipboard_receive(&self, receive: bool) -> fdo::Result<()> {
        self.state
            .set_clipboard_config(|config| config.receive = receive)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Whether the clipboard is shared as soon as a phone connects.
    #[zbus(property)]
    fn clipboard_sync_on_connect(&self) -> bool {
        self.state.clipboard_config().sync_on_connect
    }

    /// Turn the on-connect sync on or off.
    #[zbus(property)]
    async fn set_clipboard_sync_on_connect(&self, sync: bool) -> fdo::Result<()> {
        self.state
            .set_clipboard_config(|config| config.sync_on_connect = sync)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Whether copied images and files are shared with phones.
    #[zbus(property)]
    fn clipboard_share_files(&self) -> bool {
        self.state.clipboard_config().share_files
    }

    /// Turn image and file sharing on or off.
    #[zbus(property)]
    async fn set_clipboard_share_files(&self, share: bool) -> fdo::Result<()> {
        self.state
            .set_clipboard_config(|config| config.share_files = share)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Largest clipboard image or file, in megabytes.
    #[zbus(property)]
    fn clipboard_max_file_size(&self) -> u32 {
        self.state.clipboard_config().max_file_size_mb
    }

    /// Change the clipboard file size limit.
    #[zbus(property)]
    async fn set_clipboard_max_file_size(&self, megabytes: u32) -> fdo::Result<()> {
        if megabytes == 0 {
            return Err(fdo::Error::InvalidArgs("the limit must be at least 1 MB".into()));
        }
        self.state
            .set_clipboard_config(|config| config.max_file_size_mb = megabytes)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Every device object path.
    #[zbus(property)]
    async fn devices(&self) -> Vec<OwnedObjectPath> {
        self.state.paths().await
    }

    /// What a ringing phone does to the output volume, for phones without their
    /// own policy.
    #[zbus(property)]
    fn call_ringing_volume(&self) -> String {
        self.state.call_policies().global().ringing_volume.as_str().to_owned()
    }

    /// Change the ringing volume action.
    #[zbus(property)]
    async fn set_call_ringing_volume(&self, value: String) -> fdo::Result<()> {
        let action = call_action(&value)?;
        self.state
            .set_default_call_policy(|config| config.ringing_volume = action)
            .await
            .map_err(failed)
    }

    /// Whether ringing pauses local media, for phones without their own policy.
    #[zbus(property)]
    fn call_ringing_pause(&self) -> bool {
        self.state.call_policies().global().ringing_pause
    }

    /// Change whether ringing pauses local media.
    #[zbus(property)]
    async fn set_call_ringing_pause(&self, pause: bool) -> fdo::Result<()> {
        self.state
            .set_default_call_policy(|config| config.ringing_pause = pause)
            .await
            .map_err(failed)
    }

    /// What an answered call does to the output volume, for phones without
    /// their own policy.
    #[zbus(property)]
    fn call_talking_volume(&self) -> String {
        self.state.call_policies().global().talking_volume.as_str().to_owned()
    }

    /// Change the talking volume action.
    #[zbus(property)]
    async fn set_call_talking_volume(&self, value: String) -> fdo::Result<()> {
        let action = call_action(&value)?;
        self.state
            .set_default_call_policy(|config| config.talking_volume = action)
            .await
            .map_err(failed)
    }

    /// Whether an answered call mutes the microphone, for phones without their
    /// own policy.
    #[zbus(property)]
    fn call_talking_microphone(&self) -> bool {
        self.state.call_policies().global().talking_microphone
    }

    /// Change whether an answered call mutes the microphone.
    #[zbus(property)]
    async fn set_call_talking_microphone(&self, mute: bool) -> fdo::Result<()> {
        self.state
            .set_default_call_policy(|config| config.talking_microphone = mute)
            .await
            .map_err(failed)
    }

    /// Whether an answered call pauses local media, for phones without their
    /// own policy.
    #[zbus(property)]
    fn call_talking_pause(&self) -> bool {
        self.state.call_policies().global().talking_pause
    }

    /// Change whether an answered call pauses local media.
    #[zbus(property)]
    async fn set_call_talking_pause(&self, pause: bool) -> fdo::Result<()> {
        self.state
            .set_default_call_policy(|config| config.talking_pause = pause)
            .await
            .map_err(failed)
    }

    /// The protocol version peers see in the identity packet.
    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        braid_core::config::PROTOCOL_VERSION
    }

    /// The plugins this build offers, as `(id, name, description, enabled)`.
    ///
    /// The list includes plugins switched off, so a frontend can turn them
    /// back on without knowing braid's plugin ids in advance.
    #[zbus(property)]
    fn available_plugins(&self) -> Vec<(String, String, String, bool)> {
        let registry = self.state.handle().registry();
        registry
            .metadata()
            .into_iter()
            .map(|metadata| {
                (
                    metadata.id.to_owned(),
                    metadata.name.to_owned(),
                    metadata.description.to_owned(),
                    registry.is_enabled(metadata.id),
                )
            })
            .collect()
    }

    /// The commands braid offers phones, as `(id, name, shell command)`.
    #[zbus(property)]
    async fn commands(&self) -> Vec<(String, String, String)> {
        self.state
            .handle()
            .services()
            .commands
            .read()
            .await
            .iter()
            .map(|command| (command.id.clone(), command.name.clone(), command.command.clone()))
            .collect()
    }

    /// Replace the commands braid offers phones.
    async fn set_commands(&self, commands: Vec<(String, String, String)>) -> fdo::Result<()> {
        let updated: Vec<LocalCommand> = commands
            .into_iter()
            .filter_map(|(id, name, command)| {
                let id = id.trim();
                let command = command.trim();
                (!id.is_empty() && !command.is_empty()).then(|| {
                    LocalCommand::new(
                        id,
                        if name.trim().is_empty() { id } else { name.trim() },
                        command,
                    )
                })
            })
            .collect();
        self.state.command(ManagerCommand::SetCommands(updated)).await
    }

    /// Turn one plugin on or off for the whole installation.
    async fn set_plugin_enabled(&self, plugin: String, enabled: bool) -> fdo::Result<()> {
        self.state
            .set_plugin_enabled(&plugin, enabled)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }

    /// Announce ourselves, optionally to one address.
    async fn broadcast(&self, address: String) -> fdo::Result<()> {
        let address =
            parse_address(&address).map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        self.state.command(ManagerCommand::Broadcast { address }).await
    }

    /// Rename this device, as a method rather than a property write.
    #[zbus(name = "SetName")]
    async fn set_name_method(&self, name: String) -> fdo::Result<()> {
        self.state
            .set_local_name(&name)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }
}

/// Turn a `Broadcast` argument into a socket address.
///
/// Accepts `ip`, `ip:port` and `[v6]:port`; a bare address uses the protocol's
/// discovery port.
fn parse_address(address: &str) -> Result<Option<SocketAddr>> {
    let address = address.trim();
    if address.is_empty() {
        return Ok(None);
    }
    if let Ok(socket) = address.parse::<SocketAddr>() {
        return Ok(Some(socket));
    }
    if let Ok(ip) = address.parse::<IpAddr>() {
        return Ok(Some(SocketAddr::new(ip, DEFAULT_DISCOVERY_PORT)));
    }
    bail!("{address:?} is not an IP address")
}

/// `dev.braid.Device1`.
#[derive(Debug, Clone)]
pub struct DeviceService {
    state: Arc<DaemonState>,
    device_id: String,
}

impl DeviceService {
    fn new(state: Arc<DaemonState>, device_id: String) -> Self {
        Self { state, device_id }
    }

    async fn view(&self) -> fdo::Result<DeviceView> {
        self.state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))
    }
}

#[zbus::interface(name = "dev.braid.Device1")]
impl DeviceService {
    /// Device id.
    #[zbus(property)]
    async fn id(&self) -> String {
        self.device_id.clone()
    }

    /// Device name.
    #[zbus(property)]
    async fn name(&self) -> fdo::Result<String> {
        Ok(self.view().await?.name)
    }

    /// Device type.
    #[zbus(property, name = "Type")]
    async fn device_type(&self) -> fdo::Result<String> {
        Ok(self.view().await?.device_type)
    }

    /// Icon name.
    #[zbus(property)]
    async fn icon_name(&self) -> fdo::Result<String> {
        Ok(self.view().await?.icon_name)
    }

    /// Whether a connection is live.
    #[zbus(property)]
    async fn connected(&self) -> fdo::Result<bool> {
        Ok(self.view().await?.connected)
    }

    /// Whether the devices are paired.
    #[zbus(property)]
    async fn paired(&self) -> fdo::Result<bool> {
        Ok(self.view().await?.paired)
    }

    /// How the connection is encrypted.
    #[zbus(property)]
    async fn encryption_info(&self) -> fdo::Result<String> {
        Ok(self.view().await?.encryption_info)
    }

    /// The pairing state.
    #[zbus(property)]
    async fn pair_state(&self) -> fdo::Result<String> {
        Ok(self.view().await?.pair_state)
    }

    /// The pairing key.
    #[zbus(property)]
    async fn verification_key(&self) -> fdo::Result<String> {
        Ok(self.view().await?.verification_key)
    }

    /// Where the device was last reachable.
    #[zbus(property)]
    async fn host(&self) -> fdo::Result<String> {
        Ok(self.view().await?.host)
    }

    /// Capabilities the peer advertised.
    #[zbus(property)]
    async fn incoming_capabilities(&self) -> fdo::Result<Vec<String>> {
        Ok(self.view().await?.incoming_capabilities)
    }

    /// Capabilities braid advertised.
    #[zbus(property)]
    async fn outgoing_capabilities(&self) -> fdo::Result<Vec<String>> {
        Ok(self.view().await?.outgoing_capabilities)
    }

    /// Enabled plugins.
    #[zbus(property)]
    async fn plugins(&self) -> fdo::Result<Vec<String>> {
        Ok(self.view().await?.plugins)
    }

    /// Ask the device to pair.
    async fn pair(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::Pair(self.device_id.clone())).await
    }

    /// Forget the pairing.
    async fn unpair(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::Unpair(self.device_id.clone())).await
    }

    /// Accept a pairing request.
    async fn accept_pair(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::AcceptPair(self.device_id.clone())).await
    }

    /// Refuse a pairing request.
    async fn reject_pair(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::RejectPair(self.device_id.clone())).await
    }

    /// Turn one plugin on or off.
    async fn set_plugin_enabled(&self, plugin: String, enabled: bool) -> fdo::Result<()> {
        self.state
            .set_plugin_enabled(&plugin, enabled)
            .await
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Ping1`.
    PingService
);

#[zbus::interface(name = "dev.braid.Plugin.Ping1")]
impl PingService {
    /// Send a ping.
    async fn send(&self, message: String) -> fdo::Result<()> {
        let message = (!message.is_empty()).then_some(message);
        self.state
            .command(ManagerCommand::Ping { device_id: self.device_id.clone(), message })
            .await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Battery1`.
    BatteryService
);

#[zbus::interface(name = "dev.braid.Plugin.Battery1")]
impl BatteryService {
    /// Charge percentage, or `-1` when the phone has not reported one.
    #[zbus(property)]
    async fn charge(&self) -> fdo::Result<i32> {
        Ok(self.battery().await?.charge)
    }

    /// Whether the phone is charging.
    #[zbus(property)]
    async fn charging(&self) -> fdo::Result<bool> {
        Ok(self.battery().await?.charging)
    }

    /// The `thresholdEvent` of the last report.
    #[zbus(property)]
    async fn threshold_event(&self) -> fdo::Result<i32> {
        Ok(self.battery().await?.threshold_event)
    }

    /// Ask for a fresh report.
    async fn request(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<BatteryPlugin>("battery")
            .map_err(failed)?
            .request(&ctx)
            .await
            .map_err(failed)
    }
}

impl BatteryService {
    async fn battery(&self) -> fdo::Result<BatteryView> {
        Ok(self
            .state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))?
            .battery)
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Share1`.
    ShareService
);

#[zbus::interface(name = "dev.braid.Plugin.Share1")]
impl ShareService {
    /// Send files by URI.
    async fn share_files(&self, uris: Vec<String>) -> fdo::Result<()> {
        let paths =
            types::file_paths(&uris).map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        if paths.is_empty() {
            return Err(fdo::Error::InvalidArgs("no files to share".into()));
        }
        self.state
            .command(ManagerCommand::ShareFiles { device_id: self.device_id.clone(), paths })
            .await
    }

    /// Send text.
    async fn share_text(&self, text: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::ShareText { device_id: self.device_id.clone(), text })
            .await
    }

    /// Send a URL.
    async fn share_url(&self, url: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::ShareUrl { device_id: self.device_id.clone(), url })
            .await
    }

    /// A file transfer's progress.
    ///
    /// Emitted from [`run`]'s event loop rather than from a method body, so the
    /// declaration lives here only to describe the interface.
    #[zbus(signal)]
    async fn transfer_progress(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        uuid: String,
        filename: String,
        bytes: u64,
        total: u64,
        sent: bool,
        completed: bool,
    ) -> zbus::Result<()>;

    /// A file finished downloading.
    ///
    /// Emitted from [`run`]'s event loop; the path is where braid wrote it.
    #[zbus(signal)]
    async fn file_received(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        path: String,
    ) -> zbus::Result<()>;

    /// A peer announced a multi-file share.
    ///
    /// Emitted from [`run`]'s event loop; the individual files arrive as
    /// `FileReceived` signals.
    #[zbus(signal)]
    async fn batch_received(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        number_of_files: i64,
        total_payload_size: i64,
    ) -> zbus::Result<()>;
}

plugin_object!(
    /// `dev.braid.Plugin.ShareInputDevices1`.
    ShareInputDevicesService
);

#[zbus::interface(name = "dev.braid.Plugin.ShareInputDevices1")]
impl ShareInputDevicesService {
    /// The last horizontal offset a peer handed the pointer back at.
    #[zbus(property)]
    async fn release_delta_x(&self) -> f64 {
        self.last_release().await.map(|release| release.delta_x).unwrap_or(0.0)
    }

    /// The last vertical offset a peer handed the pointer back at.
    #[zbus(property)]
    async fn release_delta_y(&self) -> f64 {
        self.last_release().await.map(|release| release.delta_y).unwrap_or(0.0)
    }

    /// Ask the peer to take the pointer, entering through `edge`.
    ///
    /// `edge` is the protocol's Qt flag: 8 top, 4 left, 2 right, 1 bottom.
    async fn request_input(&self, edge: i64, delta_x: f64, delta_y: f64) -> fdo::Result<()> {
        let edge = braid_core::plugins::shareinput::Edge::from_flag(edge)
            .ok_or_else(|| fdo::Error::InvalidArgs("unknown screen edge".into()))?;
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<ShareInputPlugin>("shareinputdevices")
            .map_err(failed)?
            .request(&ctx, edge, delta_x, delta_y)
            .await
            .map_err(failed)
    }

    /// Hand the pointer back to the peer.
    async fn release(&self, delta_x: f64, delta_y: f64) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<ShareInputPlugin>("shareinputdevices")
            .map_err(failed)?
            .release(&ctx, delta_x, delta_y)
            .await
            .map_err(failed)
    }

    /// A peer asked to take the pointer.
    #[zbus(signal)]
    async fn input_requested(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        exit_edge: i64,
        delta_x: f64,
        delta_y: f64,
    ) -> zbus::Result<()>;

    /// A peer handed the pointer back.
    #[zbus(signal)]
    async fn input_released(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        delta_x: f64,
        delta_y: f64,
    ) -> zbus::Result<()>;
}

impl ShareInputDevicesService {
    async fn last_release(&self) -> Option<braid_core::plugins::shareinput::PointerRelease> {
        self.state
            .plugin::<ShareInputPlugin>("shareinputdevices")
            .ok()?
            .last_release(&self.device_id)
            .await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Digitizer1`.
    DigitizerService
);

#[zbus::interface(name = "dev.braid.Plugin.Digitizer1")]
impl DigitizerService {
    /// Whether the peer currently has a drawing session open.
    #[zbus(property)]
    async fn active(&self) -> bool {
        self.surface().await.is_some()
    }

    /// The surface width, in the peer's units.
    #[zbus(property)]
    async fn width(&self) -> i64 {
        self.surface().await.map(|surface| surface.width).unwrap_or(0)
    }

    /// The surface height, in the peer's units.
    #[zbus(property)]
    async fn height(&self) -> i64 {
        self.surface().await.map(|surface| surface.height).unwrap_or(0)
    }

    /// Ask the peer to start drawing on a surface of this size.
    ///
    /// The peer decides whether to accept; nothing changes locally until its
    /// `kdeconnect.digitizer.session` start packet arrives.
    async fn start(
        &self,
        width: i64,
        height: i64,
        resolution_x: i64,
        resolution_y: i64,
    ) -> fdo::Result<()> {
        let surface = Surface { width, height, resolution_x, resolution_y };
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<DigitizerPlugin>("digitizer")
            .map_err(failed)?
            .start_session(&ctx, surface)
            .await
            .map_err(failed)
    }

    /// Ask the peer to stop drawing.
    async fn stop(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<DigitizerPlugin>("digitizer")
            .map_err(failed)?
            .end_session(&ctx)
            .await
            .map_err(failed)
    }

    /// Send one stylus event to the peer.
    ///
    /// Positions are in the session's surface units and pressure is 0.0–1.0;
    /// `tool` is `Pen` or `Rubber`.
    async fn send_pen(
        &self,
        active: bool,
        touching: bool,
        tool: String,
        x: f64,
        y: f64,
        pressure: f64,
    ) -> fdo::Result<()> {
        let event = braid_proto::DigitizerEvent {
            active: Some(active),
            touching: Some(touching),
            tool: Some(tool),
            x: Some(x),
            y: Some(y),
            pressure: Some(pressure),
        };
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<DigitizerPlugin>("digitizer")
            .map_err(failed)?
            .send_event(&ctx, event)
            .await
            .map_err(failed)
    }

    /// A peer opened or closed a drawing session.
    #[zbus(signal)]
    async fn session_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        active: bool,
        width: i64,
        height: i64,
    ) -> zbus::Result<()>;

    /// A peer sent one stylus event.
    #[zbus(signal, name = "Pen")]
    async fn pen(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        active: bool,
        touching: bool,
        tool: String,
        x: f64,
        y: f64,
        pressure: f64,
    ) -> zbus::Result<()>;
}

impl DigitizerService {
    async fn surface(&self) -> Option<Surface> {
        self.state.plugin::<DigitizerPlugin>("digitizer").ok()?.surface(&self.device_id).await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.VirtualMonitor1`.
    VirtualMonitorService
);

#[zbus::interface(name = "dev.braid.Plugin.VirtualMonitor1")]
impl VirtualMonitorService {
    /// The resolutions the peer offers, as `(WIDTHxHEIGHT, scale)`.
    #[zbus(property)]
    async fn resolutions(&self) -> Vec<(String, f64)> {
        self.capabilities()
            .await
            .map(|capabilities| {
                capabilities
                    .resolutions
                    .into_iter()
                    .map(|entry| (entry.resolution, entry.scale))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether the peer can act as an RDP client.
    #[zbus(property)]
    async fn supports_rdp(&self) -> bool {
        self.capabilities().await.map(|capabilities| capabilities.supports_rdp).unwrap_or(false)
    }

    /// Whether the peer can host a virtual monitor itself.
    #[zbus(property)]
    async fn supports_virt_mon(&self) -> bool {
        self.capabilities()
            .await
            .map(|capabilities| capabilities.supports_virt_mon)
            .unwrap_or(false)
    }

    /// Why the peer could not start a monitor, or an empty string.
    #[zbus(property)]
    async fn failed(&self) -> String {
        self.capabilities().await.and_then(|capabilities| capabilities.failed).unwrap_or_default()
    }

    /// Tell the peer where to connect to the stream started on this desktop.
    async fn request(
        &self,
        protocol: String,
        username: String,
        password: String,
        port: u16,
    ) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<VirtualMonitorPlugin>("virtualmonitor")
            .map_err(failed)?
            .request(&ctx, &protocol, &username, &password, port)
            .await
            .map_err(failed)
    }

    /// The peer announced new display capabilities.
    #[zbus(signal)]
    async fn capabilities_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        resolutions: Vec<(String, f64)>,
        supports_rdp: bool,
        supports_virt_mon: bool,
        failed: String,
    ) -> zbus::Result<()>;
}

impl VirtualMonitorService {
    async fn capabilities(&self) -> Option<braid_core::plugins::virtualmonitor::Capabilities> {
        self.state
            .plugin::<VirtualMonitorPlugin>("virtualmonitor")
            .ok()?
            .capabilities(&self.device_id)
            .await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Clipboard1`.
    ClipboardService
);

#[zbus::interface(name = "dev.braid.Plugin.Clipboard1")]
impl ClipboardService {
    /// When the local clipboard was last published, in milliseconds.
    #[zbus(property)]
    fn local_timestamp(&self) -> i64 {
        self.state.clipboard_timestamp()
    }

    /// Publish text to this object's device.
    ///
    /// The clipboard is a property of the desktop, but the object is per
    /// device, and the Shell extension calls the object of the device the user
    /// picked. Writing to one phone must not paste into another.
    async fn send_clipboard(&self, content: String) -> fdo::Result<()> {
        if content.is_empty() {
            return Ok(());
        }
        self.state.touch_clipboard();
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        let plugin = self.state.plugin::<ClipboardPlugin>("clipboard").map_err(failed)?;
        let services = self.state.handle().services();
        plugin.publish(services, std::slice::from_ref(&ctx), ClipboardContent::Text(content)).await;
        Ok(())
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Notifications1`.
    NotificationsService
);

#[zbus::interface(name = "dev.braid.Plugin.Notifications1")]
impl NotificationsService {
    /// Mirror a desktop notification to the phone.
    ///
    /// `hints` carries the `org.freedesktop.Notifications` hints the source
    /// used; braid forwards the ones the protocol knows about.
    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        app_name: String,
        id: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        silent: bool,
    ) -> fdo::Result<()> {
        let actions = action_pairs(&actions);
        // The protocol's notification packet has no urgency or category field,
        // so the two hints the daemon understands are kept in the store's hint
        // map. They inform the phone mirroring path, not the wire packet.
        let urgency = hint_u8(&hints, "urgency").unwrap_or(if silent { 0 } else { 1 });
        let mut mirrored_hints = BTreeMap::new();
        mirrored_hints.insert("urgency".to_owned(), urgency.to_string());
        if let Some(category) = hint_string(&hints, "category") {
            mirrored_hints.insert("category".to_owned(), category.clone());
        }
        let icon = braid_desktop::icon_from_hints(&hints, "");
        let notification = MirroredNotification {
            id: if id.is_empty() { format!("braid-{}", now_ms()) } else { id },
            app_name,
            summary,
            body,
            actions,
            hints: mirrored_hints,
            silent,
            icon,
            urgency,
            category: hint_string(&hints, "category"),
            is_clearable: true,
            time: now_ms(),
        };
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<NotificationPlugin>("notification")
            .map_err(failed)?
            .publish(&ctx, &notification)
            .await
            .map_err(failed)
    }

    /// Withdraw one mirrored notification.
    async fn close(&self, id: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::DismissNotification { device_id: self.device_id.clone(), id })
            .await
    }

    /// Answer a notification that allows an inline reply.
    async fn reply(&self, request_reply_id: String, message: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::ReplyNotification {
                device_id: self.device_id.clone(),
                request_reply_id,
                message,
            })
            .await
    }

    /// Press an action button.
    async fn invoke_action(&self, id: String, key: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::InvokeNotificationAction {
                device_id: self.device_id.clone(),
                id,
                key,
            })
            .await
    }

    /// Ask the phone to re-send everything it holds.
    async fn request_all(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::RequestNotifications(self.device_id.clone())).await
    }
}

/// Pair up the flat `["key", "label", …]` list the notification protocol uses.
fn action_pairs(actions: &[String]) -> Vec<braid_desktop::Action> {
    actions
        .chunks(2)
        .filter_map(|pair| {
            let key = pair.first()?.clone();
            let label = pair.get(1).cloned().unwrap_or_else(|| key.clone());
            Some(braid_desktop::Action { key, label })
        })
        .collect()
}

/// One hint, as a string, when it is one.
fn hint_string(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    match hints.get(key).map(|value| &**value) {
        Some(Variant::Str(text)) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

/// One hint, as a small integer, when it is one.
fn hint_u8(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<u8> {
    match hints.get(key).map(|value| &**value) {
        Some(Variant::U8(value)) => Some(*value),
        Some(Variant::I32(value)) => u8::try_from(*value).ok(),
        Some(Variant::U32(value)) => u8::try_from(*value).ok(),
        _ => None,
    }
}

plugin_object!(
    /// `dev.braid.Plugin.FindMyPhone1`.
    FindMyPhoneService
);

#[zbus::interface(name = "dev.braid.Plugin.FindMyPhone1")]
impl FindMyPhoneService {
    /// Ring the phone, aloud or silently.
    async fn ring(&self, silent: bool) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<FindMyPhonePlugin>("findmyphone")
            .map_err(failed)?
            .ring_with(&ctx, silent)
            .await
            .map_err(failed)
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Lock1`.
    LockService
);

#[zbus::interface(name = "dev.braid.Plugin.Lock1")]
impl LockService {
    /// Whether the peer's screen is locked.
    #[zbus(property)]
    async fn locked(&self) -> fdo::Result<bool> {
        Ok(self.lock().await?.locked)
    }

    /// Whether the peer has reported a lock state yet.
    ///
    /// `Locked` is only meaningful when this is true; before the first report
    /// it reads as unlocked.
    #[zbus(property)]
    async fn lock_state_known(&self) -> fdo::Result<bool> {
        Ok(self.lock().await?.known)
    }

    /// Ask the peer to report its lock state.
    async fn request(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<LockPlugin>("lock")
            .map_err(failed)?
            .request_state(&ctx)
            .await
            .map_err(failed)
    }

    /// Ask the peer to lock (`true`) or unlock (`false`) its screen.
    async fn set_locked(&self, locked: bool) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<LockPlugin>("lock")
            .map_err(failed)?
            .set_locked(&ctx, locked)
            .await
            .map_err(failed)
    }
}

impl LockService {
    async fn lock(&self) -> fdo::Result<LockView> {
        Ok(self
            .state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))?
            .lock)
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Mpris1`.
    MprisService
);

#[zbus::interface(name = "dev.braid.Plugin.Mpris1")]
impl MprisService {
    /// The phone's players, under the names its peer uses.
    ///
    /// These are the names `Control`, `SetVolume`, `Seek` and `SetPosition`
    /// accept. The `org.mpris.MediaPlayer2.braid_*` names braid publishes for
    /// local MPRIS clients are accepted too, but are not listed here.
    #[zbus(property)]
    async fn players(&self) -> Vec<String> {
        match self.state.plugin::<MprisPlugin>("mpris") {
            Ok(plugin) => plugin.players(&self.device_id).await,
            Err(_) => Vec::new(),
        }
    }

    /// Ask for the phone's player list.
    async fn request_player_list(&self) -> fdo::Result<()> {
        self.send(MprisRequest::player_list()).await
    }

    /// Ask for the current track.
    async fn request_now_playing(&self, player: String) -> fdo::Result<()> {
        types::player_required(&player)
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let player = self.player_name(&player).await;
        self.send(MprisRequest::now_playing(player)).await
    }

    /// A transport action: `play`, `pause`, `next`, …
    async fn control(&self, player: String, action: String) -> fdo::Result<()> {
        types::player_required(&player)
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let action = MprisAction::from_str_opt(&action).ok_or_else(|| {
            fdo::Error::InvalidArgs(format!("{action:?} is not a transport action"))
        })?;
        let player = self.player_name(&player).await;
        self.send(MprisRequest::action(player, action)).await
    }

    /// Set the player's volume, 0-100.
    async fn set_volume(&self, player: String, volume: i32) -> fdo::Result<()> {
        types::player_required(&player)
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let player = self.player_name(&player).await;
        let request = MprisRequest {
            player,
            set_volume: Some(i64::from(volume.clamp(0, 100))),
            ..MprisRequest::default()
        };
        self.send(request).await
    }

    /// Seek by a number of microseconds.
    async fn seek(&self, player: String, offset_microseconds: i64) -> fdo::Result<()> {
        types::player_required(&player)
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let player = self.player_name(&player).await;
        self.send(MprisRequest {
            player,
            seek: Some(offset_microseconds),
            ..MprisRequest::default()
        })
        .await
    }

    /// Jump to an absolute position in seconds.
    async fn set_position(&self, player: String, position_seconds: i64) -> fdo::Result<()> {
        types::player_required(&player)
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let player = self.player_name(&player).await;
        // The wire carries milliseconds, the D-Bus API seconds.
        self.send(MprisRequest {
            player,
            set_position: Some(position_seconds * 1_000),
            ..MprisRequest::default()
        })
        .await
    }
}

impl MprisService {
    /// Accept either the phone's player name or a name braid published.
    async fn player_name(&self, player: &str) -> String {
        match self.state.plugin::<MprisPlugin>("mpris") {
            Ok(plugin) => plugin.resolve_player(&self.device_id, player).await,
            Err(_) => player.to_owned(),
        }
    }

    async fn send(&self, request: MprisRequest) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::Mpris {
                device_id: self.device_id.clone(),
                request: Box::new(request),
            })
            .await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.RunCommand1`.
    RunCommandService
);

#[zbus::interface(name = "dev.braid.Plugin.RunCommand1")]
impl RunCommandService {
    /// The phone's commands: id to label.
    #[zbus(property)]
    async fn commands(&self) -> HashMap<String, String> {
        match self.state.plugin::<RunCommandPlugin>("runcommand") {
            Ok(plugin) => plugin
                .peer_commands(&self.device_id)
                .await
                .into_iter()
                .map(|(id, entry)| (id, entry.name))
                .collect(),
            Err(_) => HashMap::new(),
        }
    }

    /// Ask the phone for its command list.
    async fn request_commands(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<RunCommandPlugin>("runcommand")
            .map_err(failed)?
            .request(&ctx)
            .await
            .map_err(failed)
    }

    /// Run one of the phone's commands.
    async fn run(&self, key: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::RunCommand { device_id: self.device_id.clone(), key })
            .await
    }

    /// The command runs braid knows about, newest last.
    ///
    /// Each entry carries the command line, whether it is still running, its
    /// exit status once it finished, and the lines it wrote as `(stream,
    /// line)` pairs.
    #[zbus(property)]
    async fn output(&self) -> Vec<HashMap<String, OwnedVariant>> {
        match self.state.plugin::<RunCommandPlugin>("runcommand") {
            Ok(plugin) => {
                plugin.runs(&self.device_id).await.iter().map(types::run_properties).collect()
            }
            Err(_) => Vec::new(),
        }
    }

    /// Ask the phone to stop the commands it is running.
    async fn stop(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<RunCommandPlugin>("runcommand")
            .map_err(failed)?
            .stop(&ctx)
            .await
            .map_err(failed)
    }

    /// Replace the commands braid offers: id to shell command.
    ///
    /// Labels are kept for ids that already exist and default to the id for new
    /// ones, because the wire format carries a single string per command.
    async fn set_commands(&self, commands: HashMap<String, String>) -> fdo::Result<()> {
        let current = self.state.handle().services().commands.read().await;
        let existing: HashMap<String, String> =
            current.iter().map(|local| (local.id.clone(), local.name.clone())).collect();
        drop(current);
        let mut updated: Vec<LocalCommand> = commands
            .into_iter()
            .map(|(id, command)| {
                let name = existing.get(&id).cloned().unwrap_or_else(|| id.clone());
                LocalCommand::new(id, name, command)
            })
            .collect();
        updated.sort_by(|left, right| left.id.cmp(&right.id));
        self.state.command(ManagerCommand::SetCommands(updated)).await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.SystemVolume1`.
    SystemVolumeService
);

#[zbus::interface(name = "dev.braid.Plugin.SystemVolume1")]
impl SystemVolumeService {
    /// The phone's sinks, as it last advertised them.
    #[zbus(property)]
    async fn sinks(&self) -> Vec<HashMap<String, OwnedVariant>> {
        match self.state.plugin::<SystemVolumePlugin>("systemvolume") {
            Ok(plugin) => plugin
                .remote_sinks(&self.device_id)
                .await
                .iter()
                .map(types::remote_sink_properties)
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Ask the phone for a fresh sink list.
    async fn request_sinks(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::RequestRemoteSinks(self.device_id.clone())).await
    }

    /// Set a sink's volume, 0-100.
    async fn set_volume(&self, name: String, volume: i32) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::RemoteSystemVolume {
                device_id: self.device_id.clone(),
                name,
                volume: Some(i64::from(volume.clamp(0, 100))),
                muted: None,
                default: false,
            })
            .await
    }

    /// Mute or unmute a sink.
    async fn set_muted(&self, name: String, muted: bool) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::RemoteSystemVolume {
                device_id: self.device_id.clone(),
                name,
                volume: None,
                muted: Some(muted),
                default: false,
            })
            .await
    }

    /// Make a sink the phone's default output.
    async fn set_default(&self, name: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::RemoteSystemVolume {
                device_id: self.device_id.clone(),
                name,
                volume: None,
                muted: None,
                default: true,
            })
            .await
    }
}

/// `dev.braid.Audio1`, on the daemon object.
#[derive(Debug, Clone)]
pub struct AudioService {
    state: Arc<DaemonState>,
}

impl AudioService {
    fn new(state: Arc<DaemonState>) -> Self {
        Self { state }
    }
}

#[zbus::interface(name = "dev.braid.Audio1")]
impl AudioService {
    /// The desktop's own sinks.
    #[zbus(property)]
    async fn sinks(&self) -> Vec<HashMap<String, OwnedVariant>> {
        self.state
            .handle()
            .services()
            .sinks
            .sinks()
            .await
            .unwrap_or_default()
            .iter()
            .map(types::sink_properties)
            .collect()
    }

    /// Re-publish the local sink list to connected phones.
    async fn request_sinks(&self) -> fdo::Result<()> {
        let sinks = self.state.handle().services().sinks.sinks().await.map_err(failed)?;
        self.state.command(ManagerCommand::PublishSinkList(sinks)).await
    }

    /// Set a local sink's volume, 0-100.
    async fn set_volume(&self, name: String, volume: i32) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::LocalSystemVolume {
                name,
                volume: Some(i64::from(volume.clamp(0, 100))),
                muted: None,
                default: false,
            })
            .await
    }

    /// Mute or unmute a local sink.
    async fn set_muted(&self, name: String, muted: bool) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::LocalSystemVolume {
                name,
                volume: None,
                muted: Some(muted),
                default: false,
            })
            .await
    }

    /// Make a local sink the desktop's default output.
    async fn set_default(&self, name: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::LocalSystemVolume {
                name,
                volume: None,
                muted: None,
                default: true,
            })
            .await
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Connectivity1`.
    ConnectivityService
);

#[zbus::interface(name = "dev.braid.Plugin.Connectivity1")]
impl ConnectivityService {
    /// Radio access technology.
    #[zbus(property)]
    async fn network_type(&self) -> fdo::Result<String> {
        Ok(self.connectivity().await?.network_type)
    }

    /// Signal strength, 0-100.
    #[zbus(property)]
    async fn signal_strength(&self) -> fdo::Result<i32> {
        Ok(self.connectivity().await?.signal_strength)
    }

    /// The carrier's name.
    #[zbus(property)]
    async fn subscription_name(&self) -> fdo::Result<String> {
        Ok(self.connectivity().await?.subscription_name)
    }

    /// Ask for a fresh report.
    async fn request(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<ConnectivityPlugin>("connectivity_report")
            .map_err(failed)?
            .request(&ctx)
            .await
            .map_err(failed)
    }
}

impl ConnectivityService {
    async fn connectivity(&self) -> fdo::Result<ConnectivityView> {
        Ok(self
            .state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))?
            .connectivity)
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Mousepad1`.
    MousepadService
);

#[zbus::interface(name = "dev.braid.Plugin.Mousepad1")]
impl MousepadService {
    /// The keyboard state braid last announced.
    #[zbus(property)]
    async fn keyboard_state(&self) -> fdo::Result<bool> {
        Ok(self
            .state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))?
            .keyboard_state)
    }

    /// Send a pointer or button event to the phone.
    ///
    /// The dictionary is the packet body verbatim: `dx`/`dy`, `singleclick`,
    /// `key`, `specialKey` and so on, as `kdeconnect.mousepad.request` defines
    /// them.
    async fn send_pointer(&self, event: HashMap<String, OwnedVariant>) -> fdo::Result<()> {
        self.send_event("kdeconnect.mousepad.request", event).await
    }

    /// Send a presenter move: `dx` and `dy` as screen fractions.
    async fn send_presenter(&self, event: HashMap<String, OwnedVariant>) -> fdo::Result<()> {
        self.send_event("kdeconnect.presenter", event).await
    }

    /// Tell the phone whether the desktop keyboard is open.
    async fn send_keyboard_state(&self, state: bool) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        ctx.send("kdeconnect.mousepad.keyboardstate", &serde_json::json!({ "state": state }))
            .await
            .map_err(failed)?;
        if let Some(view) = self.state.views.write().await.get_mut(&self.device_id) {
            view.keyboard_state = state;
        }
        Ok(())
    }

    /// A keypress the phone echoed back.
    #[zbus(signal)]
    async fn echo(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        key: String,
        special_key: i64,
    ) -> zbus::Result<()>;
}

impl MousepadService {
    async fn send_event(
        &self,
        packet_type: &str,
        event: HashMap<String, OwnedVariant>,
    ) -> fdo::Result<()> {
        let body: braid_proto::Body = event
            .into_iter()
            .map(|(key, value)| {
                (key, serde_json::to_value(&value).unwrap_or(serde_json::Value::Null))
            })
            .collect();
        let packet = braid_proto::Packet {
            packet_type: packet_type.to_owned(),
            body,
            ..braid_proto::Packet::new(packet_type)
        };
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        ctx.send_packet(packet).await.map_err(failed)
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Sftp1`.
    SftpService
);

#[zbus::interface(name = "dev.braid.Plugin.Sftp1")]
impl SftpService {
    /// Whether a mount is live.
    #[zbus(property)]
    async fn mounted(&self) -> bool {
        self.mount_state().await.is_some()
    }

    /// Where it is mounted.
    #[zbus(property)]
    async fn mount_point(&self) -> String {
        self.mount_state()
            .await
            .map(|mount| mount.path.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The `sftp://` URI.
    #[zbus(property)]
    async fn uri(&self) -> String {
        self.mount_state().await.map(|mount| mount.uri).unwrap_or_default()
    }

    /// The folders the phone shared, as `(name, local path)`.
    #[zbus(property)]
    async fn folders(&self) -> Vec<(String, String)> {
        self.mount_state()
            .await
            .map(|mount| {
                mount
                    .folders
                    .into_iter()
                    .map(|folder| (folder.name, folder.path.to_string_lossy().into_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Mount the phone's filesystem.
    ///
    /// The mount itself only happens once the phone answers the
    /// `kdeconnect.sftp.request` packet, so this waits for the plugin to
    /// report one instead of returning as soon as the request was sent.
    async fn mount(&self) -> fdo::Result<()> {
        let view = self
            .state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))?;
        if !view.connected {
            return Err(fdo::Error::Failed(format!("{} is not connected", view.name)));
        }
        self.state
            .command(ManagerCommand::Sftp { device_id: self.device_id.clone(), start: true })
            .await?;

        let plugin = self
            .state
            .plugin::<SftpPlugin>("sftp")
            .map_err(|error| fdo::Error::Failed(error.to_string()))?;
        for _ in 0..40 {
            if plugin.mounted(&self.device_id).await.is_some() {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        Err(fdo::Error::Failed("the phone did not offer SFTP in time".into()))
    }

    /// Unmount it.
    async fn unmount(&self) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::Sftp { device_id: self.device_id.clone(), start: false })
            .await
    }
}

impl SftpService {
    /// The live mount, read from the plugin so the properties cannot drift.
    async fn mount_state(&self) -> Option<braid_core::plugins::sftp::Mount> {
        match self.state.plugin::<SftpPlugin>("sftp") {
            Ok(plugin) => plugin.mounted(&self.device_id).await,
            Err(_) => None,
        }
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Contacts1`.
    ContactsService
);

#[zbus::interface(name = "dev.braid.Plugin.Contacts1")]
impl ContactsService {
    /// The cached address book.
    #[zbus(property)]
    async fn contacts(&self) -> Vec<HashMap<String, OwnedVariant>> {
        self.state
            .handle()
            .services()
            .store
            .contacts()
            .await
            .unwrap_or_default()
            .iter()
            .map(types::contact_properties)
            .collect()
    }

    /// Ask the phone for its uid index.
    async fn refresh(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<ContactsPlugin>("contacts")
            .map_err(failed)?
            .request_index(&ctx)
            .await
            .map_err(failed)
    }

    /// Fetch specific vCards.
    #[zbus(name = "RequestVCards")]
    async fn request_vcards(&self, uids: Vec<String>) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<ContactsPlugin>("contacts")
            .map_err(failed)?
            .request_vcards(&ctx, uids)
            .await
            .map_err(failed)
    }
}

plugin_object!(
    /// `dev.braid.Plugin.Sms1`.
    SmsService
);

#[zbus::interface(name = "dev.braid.Plugin.Sms1")]
impl SmsService {
    /// Cached conversations, newest first.
    #[zbus(property)]
    async fn conversations(&self) -> Vec<HashMap<String, OwnedVariant>> {
        self.state
            .handle()
            .services()
            .store
            .conversations()
            .await
            .unwrap_or_default()
            .iter()
            .map(types::conversation_properties)
            .collect()
    }

    /// Ask for messages in a time range.
    async fn request_conversations(&self, range_start: i32, range_end: i32) -> fdo::Result<()> {
        // The protocol has no range in its request; braid asks for the latest
        // message in every thread, and the UI filters what it shows.
        if range_start != 0 || range_end != 0 {
            tracing::debug!(range_start, range_end, "the SMS request carries no range");
        }
        self.state.command(ManagerCommand::RequestConversations(self.device_id.clone())).await
    }

    /// Ask for one thread.
    ///
    /// The thread id is the string the conversation list hands out: either the
    /// phone's numeric id or a `local:` id for a conversation with no phone id
    /// yet. Only the former can be fetched.
    async fn request_conversation(&self, thread_id: String) -> fdo::Result<()> {
        self.state
            .command(ManagerCommand::RequestConversation {
                device_id: self.device_id.clone(),
                thread_id,
            })
            .await
    }

    /// Ask for the thread list.
    async fn request_threads(&self) -> fdo::Result<()> {
        self.state.command(ManagerCommand::RequestConversations(self.device_id.clone())).await
    }

    /// The cached messages in one thread, oldest first.
    ///
    /// Reading the cache lets the messaging window draw a conversation
    /// immediately, and keep working while the phone is offline. The phone is
    /// still asked for a fresh copy; this only removes the blank wait.
    async fn messages(&self, thread_id: String) -> fdo::Result<Vec<HashMap<String, OwnedVariant>>> {
        if thread_id.is_empty() {
            return Ok(Vec::new());
        }
        // The newest messages, not the oldest: a long thread must open on the
        // exchange the user actually had last.
        self.state
            .handle()
            .services()
            .store
            .recent_messages(&thread_id, 500)
            .await
            .map(|messages| messages.iter().map(types::message_properties).collect())
            .map_err(failed)
    }

    /// Mark every received message in a thread as read.
    ///
    /// The phone has no packet for this; the desktop keeps its own unread
    /// count so the badge clears when the conversation is opened.
    async fn mark_read(&self, thread_id: String) -> fdo::Result<()> {
        if thread_id.is_empty() {
            return Ok(());
        }
        self.state.handle().services().store.mark_read(&thread_id).await.map_err(failed)
    }

    /// Send a message.
    ///
    /// Only the first address is used: the protocol's send request carries a
    /// single conversation.
    async fn send(&self, addresses: Vec<String>, body: String, sub_id: i64) -> fdo::Result<()> {
        let address = addresses
            .into_iter()
            .next()
            .ok_or_else(|| fdo::Error::InvalidArgs("no address to send to".into()))?;
        if body.is_empty() {
            return Err(fdo::Error::InvalidArgs("the message is empty".into()));
        }
        if sub_id != 0 {
            tracing::debug!(sub_id, "the protocol has no subscription id");
        }
        self.state
            .command(ManagerCommand::SendSms { device_id: self.device_id.clone(), address, body })
            .await
    }

    /// Ask the phone for one MMS attachment.
    ///
    /// `part_id` and `unique_identifier` come from the message's attachment
    /// list. The file arrives by payload transfer; `AttachmentReceived` names
    /// where it was written.
    async fn request_attachment(&self, part_id: i64, unique_identifier: String) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<SmsPlugin>("sms")
            .map_err(failed)?
            .request_attachment(&ctx, part_id, unique_identifier)
            .await
            .map_err(failed)
    }

    /// Where a downloaded attachment was written, or an empty string.
    async fn attachment_path(&self, unique_identifier: String) -> fdo::Result<String> {
        Ok(self
            .state
            .plugin::<SmsPlugin>("sms")
            .map_err(failed)?
            .attachment(&unique_identifier)
            .await
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default())
    }

    /// Send a message with files attached.
    ///
    /// The files are read here and inlined into the packet, which is how the
    /// protocol carries outgoing MMS parts.
    async fn send_with_attachments(
        &self,
        addresses: Vec<String>,
        body: String,
        files: Vec<String>,
    ) -> fdo::Result<()> {
        if addresses.is_empty() {
            return Err(fdo::Error::InvalidArgs("no address to send to".into()));
        }
        if body.is_empty() && files.is_empty() {
            return Err(fdo::Error::InvalidArgs("the message is empty".into()));
        }
        let attachments = SmsPlugin::attachments_from_paths(&files)
            .await
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<SmsPlugin>("sms")
            .map_err(failed)?
            .send_with_attachments(&ctx, addresses, body, attachments)
            .await
            .map_err(failed)
    }

    /// A message the phone reported.
    #[zbus(signal)]
    async fn messages_received(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        messages: Vec<HashMap<String, OwnedVariant>>,
    ) -> zbus::Result<()>;

    /// An MMS attachment finished downloading.
    #[zbus(signal)]
    async fn attachment_received(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        unique_identifier: String,
        filename: String,
        path: String,
        size: u64,
    ) -> zbus::Result<()>;
}

plugin_object!(
    /// `dev.braid.Plugin.Telephony1`.
    TelephonyService
);

#[zbus::interface(name = "dev.braid.Plugin.Telephony1")]
impl TelephonyService {
    /// `ringing`, `talking`, `missedCall`, …
    #[zbus(property)]
    async fn event(&self) -> fdo::Result<String> {
        Ok(self.telephony().await?.event)
    }

    /// The caller's name, when known.
    #[zbus(property)]
    async fn display_name(&self) -> fdo::Result<String> {
        Ok(self.telephony().await?.display_name)
    }

    /// The caller's number, when the phone reported one.
    #[zbus(property)]
    async fn address(&self) -> fdo::Result<String> {
        Ok(self.telephony().await?.address)
    }

    /// Base64 PNG of the caller's photo, when the phone sent one.
    #[zbus(property)]
    async fn thumbnail(&self) -> fdo::Result<String> {
        Ok(self.telephony().await?.thumbnail)
    }

    /// What this phone's ring does to the output volume.
    #[zbus(property)]
    fn ringing_volume(&self) -> String {
        self.state.call_policy(&self.device_id).ringing_volume.as_str().to_owned()
    }

    /// Change what this phone's ring does to the output volume.
    #[zbus(property)]
    async fn set_ringing_volume(&self, value: String) -> fdo::Result<()> {
        let action = call_action(&value)?;
        self.state
            .set_call_policy_for(&self.device_id, |config| config.ringing_volume = action)
            .await
            .map_err(failed)
    }

    /// Whether this phone's ring pauses local media.
    #[zbus(property)]
    fn ringing_pause(&self) -> bool {
        self.state.call_policy(&self.device_id).ringing_pause
    }

    /// Change whether this phone's ring pauses local media.
    #[zbus(property)]
    async fn set_ringing_pause(&self, pause: bool) -> fdo::Result<()> {
        self.state
            .set_call_policy_for(&self.device_id, |config| config.ringing_pause = pause)
            .await
            .map_err(failed)
    }

    /// What an answered call on this phone does to the output volume.
    #[zbus(property)]
    fn talking_volume(&self) -> String {
        self.state.call_policy(&self.device_id).talking_volume.as_str().to_owned()
    }

    /// Change what an answered call on this phone does to the output volume.
    #[zbus(property)]
    async fn set_talking_volume(&self, value: String) -> fdo::Result<()> {
        let action = call_action(&value)?;
        self.state
            .set_call_policy_for(&self.device_id, |config| config.talking_volume = action)
            .await
            .map_err(failed)
    }

    /// Whether an answered call on this phone mutes the microphone.
    #[zbus(property)]
    fn talking_microphone(&self) -> bool {
        self.state.call_policy(&self.device_id).talking_microphone
    }

    /// Change whether an answered call on this phone mutes the microphone.
    #[zbus(property)]
    async fn set_talking_microphone(&self, mute: bool) -> fdo::Result<()> {
        self.state
            .set_call_policy_for(&self.device_id, |config| config.talking_microphone = mute)
            .await
            .map_err(failed)
    }

    /// Whether an answered call on this phone pauses local media.
    #[zbus(property)]
    fn talking_pause(&self) -> bool {
        self.state.call_policy(&self.device_id).talking_pause
    }

    /// Change whether an answered call on this phone pauses local media.
    #[zbus(property)]
    async fn set_talking_pause(&self, pause: bool) -> fdo::Result<()> {
        self.state
            .set_call_policy_for(&self.device_id, |config| config.talking_pause = pause)
            .await
            .map_err(failed)
    }

    /// Follow the default call policy again instead of this phone's own.
    async fn reset_policy(&self) -> fdo::Result<()> {
        self.state.reset_call_policy_for(&self.device_id).await.map_err(failed)
    }

    /// Silence the ringing phone.
    ///
    /// This only affects an incoming call's ringer; a connected call keeps the
    /// desktop quiet.
    async fn mute(&self) -> fdo::Result<()> {
        let ctx = self.state.context(&self.device_id).await.map_err(failed)?;
        self.state
            .plugin::<TelephonyPlugin>("telephony")
            .map_err(failed)?
            .mute(&ctx)
            .await
            .map_err(failed)
    }
}

impl TelephonyService {
    async fn telephony(&self) -> fdo::Result<TelephonyView> {
        Ok(self
            .state
            .view(&self.device_id)
            .await
            .ok_or_else(|| fdo::Error::Failed("the device is gone".into()))?
            .telephony)
    }
}

/// Turn an error into a D-Bus failure.
fn failed(error: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(error.to_string())
}

/// Parse a volume action, naming the accepted values in the error.
fn call_action(value: &str) -> fdo::Result<VolumeAction> {
    VolumeAction::from_wire(value).ok_or_else(|| {
        fdo::Error::InvalidArgs(format!(
            "unknown volume action {value:?}; expected nothing, lower, mute or restore"
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_parsed_leniently() {
        assert_eq!(parse_address("").unwrap(), None);
        assert_eq!(
            parse_address("192.168.1.4").unwrap(),
            Some(SocketAddr::from(([192, 168, 1, 4], DEFAULT_DISCOVERY_PORT)))
        );
        assert_eq!(
            parse_address("192.168.1.4:1717").unwrap(),
            Some(SocketAddr::from(([192, 168, 1, 4], 1717)))
        );
        assert!(parse_address("localhost").is_err());
    }

    #[test]
    fn notification_actions_pair_up() {
        let actions = vec!["reply".to_owned(), "Reply".to_owned(), "open".to_owned()];
        let pairs = super::action_pairs(&actions);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[1].label, "open");
    }

    #[test]
    fn changed_properties_only_list_what_moved() {
        let mut view =
            DeviceView { name: "phone".into(), connected: false, ..DeviceView::default() };
        let previous = view.clone();
        view.connected = true;
        let changed = view.changed_from(&previous);
        assert_eq!(changed.len(), 1);
        assert!(changed.contains_key("Connected"));
    }

    #[test]
    fn battery_defaults_to_unknown() {
        assert_eq!(BatteryView::default().charge, -1);
    }

    #[test]
    fn a_call_publishes_the_caller_photo_and_clears_it_on_cancel() {
        // The Shell extension draws the caller's photo from this property, so
        // it has to be part of the change set, including the empty value that
        // withdraws the notification.
        let view = DeviceView::default();
        let mut ringing = view.clone();
        ringing.telephony = TelephonyView {
            event: "ringing".into(),
            display_name: "Alice".into(),
            address: "+15550001".into(),
            thumbnail: "iVBORw0KGgo=".into(),
        };

        let changed = ringing.telephony_changed(&view);
        assert_eq!(changed.len(), 4);
        assert!(changed.contains_key("Event"));
        assert!(changed.contains_key("DisplayName"));
        assert!(changed.contains_key("Address"));
        assert!(changed.contains_key("Thumbnail"));

        let mut cancelled = ringing.clone();
        cancelled.telephony = TelephonyView::default();
        let changed = cancelled.telephony_changed(&ringing);
        assert!(changed.contains_key("Thumbnail"), "the stale photo must be cleared");
    }

    #[test]
    fn an_unknown_volume_action_is_rejected() {
        assert_eq!(call_action("mute").unwrap(), VolumeAction::Mute);
        assert_eq!(call_action("restore").unwrap(), VolumeAction::Restore);
        assert!(call_action("shout").is_err());
    }
}
