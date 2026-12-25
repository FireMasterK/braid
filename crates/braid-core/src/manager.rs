//! The device manager: discovery, connections, pairing and command dispatch.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use braid_desktop::Message;
use braid_proto::{DeviceType, Identity, MprisRequest, MprisState, Packet, now_ms, now_secs};
use crossfire::{MAsyncRx, MAsyncTx, mpmc};
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::config::Config;
use crate::device::RemoteDevice;
use crate::pairing::{PairState, VerificationKey};
use crate::plugin::PluginContext;
use crate::plugin_registry::PluginRegistry;
use crate::plugins;
use crate::services::{ClipboardContent, DesktopServices};
use crate::session::{Session, SessionOrigin};
use crate::transport::{
    Channel, DiscoveredPeer, HANDSHAKE_TIMEOUT, PeerCertificate, Transport, TransportEvent, dial,
};
use crate::trust::{Certificate, TrustStore};

/// A point-in-time view of one device, shaped for the D-Bus properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSnapshot {
    /// Device id.
    pub id: String,
    /// Device name.
    pub name: String,
    /// Device type, e.g. `phone`.
    pub device_type: String,
    /// Connection state.
    pub state: String,
    /// Whether the device is paired.
    pub paired: bool,
    /// The pairing key, while a pairing is in flight.
    pub verification_key: Option<String>,
    /// Unix milliseconds of the last connection.
    pub last_seen: i64,
    /// The peer's incoming capabilities.
    pub capabilities: Vec<String>,
}

/// Everything the daemon's D-Bus layer and the UI react to.
#[derive(Debug, Clone)]
pub enum ManagerEvent {
    /// A device was added to the manager.
    DeviceAdded(DeviceSnapshot),
    /// A device's state changed.
    DeviceChanged(DeviceSnapshot),
    /// A device was forgotten.
    DeviceRemoved(String),
    /// A live connection closed.
    Disconnected {
        /// The device.
        device_id: String,
    },
    /// A peer asked to pair and needs the user's answer.
    PairRequested {
        /// The device.
        device_id: String,
        /// Its name.
        device_name: String,
        /// The key both screens must show.
        verification_key: String,
    },
    /// A pairing attempt finished.
    PairingFinished {
        /// The device.
        device_id: String,
        /// Whether pairing succeeded.
        paired: bool,
    },
    /// A paired device was unpaired, locally or by the peer.
    Unpaired {
        /// The device.
        device_id: String,
    },
    /// A phone notification arrived.
    Notification {
        /// The device.
        device_id: String,
        /// Application name.
        app_name: String,
        /// Title.
        title: String,
        /// Body.
        body: String,
        /// Action key and label pairs.
        actions: Vec<(String, String)>,
        /// The id an inline reply must carry, when the notification allows one.
        reply_id: Option<String>,
        /// Whether the notification asked to stay quiet.
        silent: bool,
    },
    /// A phone notification was withdrawn.
    NotificationClosed {
        /// The device.
        device_id: String,
        /// The peer's notification id.
        id: String,
    },
    /// A peer asked to take over the pointer.
    ShareInputRequested {
        /// The device.
        device_id: String,
        /// The edge it left through, as a Qt edge flag.
        exit_edge: i64,
        /// Horizontal offset within the edge.
        delta_x: f64,
        /// Vertical offset within the edge.
        delta_y: f64,
    },
    /// A peer handed the pointer back.
    ShareInputReleased {
        /// The device.
        device_id: String,
        /// Horizontal offset from the edge.
        delta_x: f64,
        /// Vertical offset from the edge.
        delta_y: f64,
    },
    /// A peer announced a multi-file share.
    ShareBatch {
        /// The device.
        device_id: String,
        /// How many files follow.
        number_of_files: i64,
        /// Their combined size, in bytes.
        total_payload_size: i64,
    },
    /// Text, a URL or a file share arrived.
    Share {
        /// The device.
        device_id: String,
        /// `text`, `url` or `file`.
        kind: String,
        /// The text or URL, or the received file's path.
        text: String,
    },
    /// A file finished downloading.
    FileReceived {
        /// The device.
        device_id: String,
        /// Where it was written.
        path: PathBuf,
    },
    /// A file transfer reported how far it has got.
    ///
    /// Emitted at most a few times a second, and once more when the transfer
    /// ends, so the UI can show a progress bar without flooding the bus.
    TransferProgress {
        /// The device.
        device_id: String,
        /// Identifies the transfer across its updates.
        uuid: String,
        /// The file's name.
        filename: String,
        /// Bytes moved so far.
        bytes: u64,
        /// The file's total size.
        total: u64,
        /// Whether braid sent the file rather than receiving it.
        sent: bool,
        /// Whether the transfer has finished, successfully or not.
        completed: bool,
    },
    /// A phone's battery changed.
    Battery {
        /// The device.
        device_id: String,
        /// Charge percentage.
        charge: i64,
        /// Whether it is charging.
        charging: bool,
        /// The threshold the phone just crossed: `1` low, `2` full, `0` none.
        ///
        /// The phone reports it once per crossing, which is what makes it a
        /// usable notification trigger.
        threshold: i64,
    },
    /// A peer reported its screen lock state.
    Lock {
        /// The device.
        device_id: String,
        /// Whether the peer's screen is locked.
        locked: bool,
    },
    /// A peer opened or closed a drawing tablet session.
    DigitizerSession {
        /// The device.
        device_id: String,
        /// Whether the session is now open.
        active: bool,
        /// Surface width, in the peer's units.
        width: i64,
        /// Surface height, in the peer's units.
        height: i64,
    },
    /// A peer sent one stylus event.
    DigitizerEvent {
        /// The device.
        device_id: String,
        /// Whether the tool is in range.
        active: bool,
        /// Whether the tool is touching the surface.
        touching: bool,
        /// `Pen` or `Rubber`.
        tool: String,
        /// Horizontal position within the surface.
        x: f64,
        /// Vertical position within the surface.
        y: f64,
        /// Pressure, 0.0 through 1.0.
        pressure: f64,
    },
    /// A peer announced what it can display as a virtual monitor.
    VirtualMonitor {
        /// The device.
        device_id: String,
        /// Resolutions it offers, as `(WIDTHxHEIGHT, scale)`.
        resolutions: Vec<(String, f64)>,
        /// Whether it can act as an RDP client.
        supports_rdp: bool,
        /// Whether it can host a virtual monitor itself.
        supports_virt_mon: bool,
        /// Why it could not start a monitor, when it said so.
        failed: Option<String>,
    },
    /// A phone's cellular signal changed.
    Connectivity {
        /// The device.
        device_id: String,
        /// Carrier name.
        name: String,
        /// Radio access technology.
        network_type: String,
        /// Signal strength percentage.
        signal_strength: i64,
    },
    /// A command's output or exit status changed.
    RunCommandChanged {
        /// The device.
        device_id: String,
    },
    /// A phone published or updated an MPRIS player.
    MprisChanged {
        /// The device.
        device_id: String,
    },
    /// A phone published or updated its audio sinks.
    SystemVolumeChanged {
        /// The device.
        device_id: String,
    },
    /// A phone reported an SMS.
    Sms {
        /// The device.
        device_id: String,
        /// The message as the cache stored it, so every listener sees the same
        /// id, thread and direction the next read will return.
        message: Box<Message>,
    },
    /// An MMS attachment finished downloading.
    SmsAttachment {
        /// The device.
        device_id: String,
        /// The identifier the message's attachment list used.
        unique_identifier: String,
        /// The file's name on the phone.
        filename: String,
        /// Where braid wrote it.
        path: String,
        /// How many bytes arrived.
        size: u64,
    },
    /// A phone reported a call.
    Telephony {
        /// The device.
        device_id: String,
        /// `ringing`, `talking`, `missedCall`, `incoming` or similar.
        event: String,
        /// The number.
        address: String,
        /// The contact's name, when known.
        display_name: String,
        /// Base64-encoded PNG of the contact's photo, when the phone has one.
        thumbnail: String,
    },
    /// An SFTP mount became available.
    SftpReady {
        /// The device.
        device_id: String,
        /// The `sftp://` URI.
        uri: String,
        /// The local mount point.
        mount_point: PathBuf,
    },
    /// An SFTP mount went away.
    SftpRemoved {
        /// The device.
        device_id: String,
    },
    /// An operation the user asked for failed.
    Error {
        /// The device involved, if any.
        device_id: Option<String>,
        /// What went wrong.
        message: String,
    },
}

/// Commands the daemon and CLI issue to the manager.
#[derive(Debug)]
pub enum ManagerCommand {
    /// Dial a known device.
    Connect(String),
    /// Close a device's connection.
    Disconnect(String),
    /// Ask a device to pair.
    Pair(String),
    /// Accept an incoming pairing request.
    AcceptPair(String),
    /// Refuse an incoming pairing request.
    RejectPair(String),
    /// Unpair a device.
    Unpair(String),
    /// Send a ping.
    Ping {
        /// The device.
        device_id: String,
        /// Optional message.
        message: Option<String>,
    },
    /// Ring a phone.
    Ring(String),
    /// Silence a ringing or ongoing call on a phone and undo the local audio
    /// changes that call asked for.
    MuteCall(String),
    /// Share text.
    ShareText {
        /// The device.
        device_id: String,
        /// The text.
        text: String,
    },
    /// Share a URL.
    ShareUrl {
        /// The device.
        device_id: String,
        /// The URL.
        url: String,
    },
    /// Share a file.
    ShareFile {
        /// The device.
        device_id: String,
        /// The file.
        path: PathBuf,
    },
    /// Share several files as one announced batch.
    ShareFiles {
        /// The device.
        device_id: String,
        /// The files.
        paths: Vec<PathBuf>,
    },
    /// The desktop clipboard changed.
    PublishClipboard(ClipboardContent),
    /// Publish a desktop notification to every connected phone.
    PublishNotification(Box<braid_desktop::MirroredNotification>),
    /// A desktop notification was withdrawn; tell every phone.
    WithdrawNotification(String),
    /// Reply to a mirrored notification.
    ReplyNotification {
        /// The device.
        device_id: String,
        /// The reply id from the notification.
        request_reply_id: String,
        /// The text.
        message: String,
    },
    /// Press a mirrored notification's action.
    InvokeNotificationAction {
        /// The device.
        device_id: String,
        /// The peer's notification id.
        id: String,
        /// The action key.
        key: String,
    },
    /// Dismiss a mirrored notification on the phone.
    DismissNotification {
        /// The device.
        device_id: String,
        /// The peer's notification id.
        id: String,
    },
    /// Ask a phone to re-send its notifications.
    RequestNotifications(String),
    /// Send an SMS.
    SendSms {
        /// The device.
        device_id: String,
        /// Recipient.
        address: String,
        /// Message.
        body: String,
    },
    /// Ask for the latest message in every thread.
    RequestConversations(String),
    /// Ask for one thread.
    RequestConversation {
        /// The device.
        device_id: String,
        /// The thread, as the cache names it. Only a phone thread id can be
        /// requested; a `local:` id has nothing on the phone yet.
        thread_id: String,
    },
    /// Control a remote media player.
    Mpris {
        /// The device.
        device_id: String,
        /// The request.
        request: Box<MprisRequest>,
    },
    /// A local player changed; mirror it to every connected phone.
    PublishMpris {
        /// The `kdeconnect.mpris` body.
        state: Box<MprisState>,
    },
    /// The set of local players changed; mirror the list to every phone.
    PublishMprisPlayers(Vec<String>),
    /// Control a local audio sink, from the desktop's own UI.
    LocalSystemVolume {
        /// Sink name.
        name: String,
        /// New volume percentage.
        volume: Option<i64>,
        /// New mute state.
        muted: Option<bool>,
        /// Make this sink the default output.
        default: bool,
    },
    /// Ask a phone for its audio sinks.
    RequestRemoteSinks(String),
    /// Control one of a phone's audio sinks.
    RemoteSystemVolume {
        /// The device.
        device_id: String,
        /// Sink name.
        name: String,
        /// New volume percentage.
        volume: Option<i64>,
        /// New mute state.
        muted: Option<bool>,
        /// Make this sink the phone's default output.
        default: bool,
    },
    /// A local sink list changed; mirror it to every connected phone.
    PublishSinkList(Vec<braid_desktop::Sink>),
    /// One local sink changed; mirror it to every connected phone.
    PublishSinkUpdate(braid_desktop::Sink),
    /// Run one of a phone's commands.
    RunCommand {
        /// The device.
        device_id: String,
        /// Command key.
        key: String,
    },
    /// Start or stop an SFTP mount.
    Sftp {
        /// The device.
        device_id: String,
        /// Whether to start rather than stop.
        start: bool,
    },
    /// Re-announce this device on the network, or to one address.
    Broadcast {
        /// Where to send it, defaulting to the broadcast address.
        address: Option<std::net::SocketAddr>,
    },
    /// Replace the commands offered through the `runcommand` plugin.
    SetCommands(Vec<crate::services::LocalCommand>),
    /// Start or stop announcing this device on the network.
    SetDiscoverable(bool),
    /// Stop every session and the transport.
    Shutdown,
}

/// The clonable half of the manager, used by D-Bus objects and the CLI.
#[derive(Debug, Clone)]
pub struct ManagerHandle {
    inner: Arc<Inner>,
}

impl ManagerHandle {
    /// A stream of manager events.
    pub fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.inner.broadcast.subscribe()
    }

    /// Send a command.
    pub async fn command(&self, command: ManagerCommand) -> Result<()> {
        self.inner
            .commands
            .send(command)
            .await
            .map_err(|_| anyhow::anyhow!("the manager has stopped"))
    }

    /// Every device the manager knows about.
    pub async fn devices(&self) -> Vec<Arc<RemoteDevice>> {
        self.inner.devices.read().await.values().cloned().collect()
    }

    /// One device by id.
    pub async fn device(&self, device_id: &str) -> Option<Arc<RemoteDevice>> {
        self.inner.devices.read().await.get(device_id).cloned()
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// The desktop services the manager runs against.
    pub fn services(&self) -> &Arc<DesktopServices> {
        &self.inner.services
    }

    /// A point-in-time view of one device, or `None` once it is gone.
    pub async fn snapshot(&self, device_id: &str) -> Option<DeviceSnapshot> {
        let device = self.device(device_id).await?;
        Some(self.inner.snapshot(&device).await)
    }

    /// Point-in-time views of every device the manager knows, including
    /// remembered devices that have not connected in this run.
    pub async fn snapshots(&self) -> Vec<DeviceSnapshot> {
        let devices = self.devices().await;
        let mut snapshots = Vec::with_capacity(devices.len());
        for device in devices {
            snapshots.push(self.inner.snapshot(&device).await);
        }
        snapshots
    }

    /// The plugin registry.
    pub fn registry(&self) -> &PluginRegistry {
        &self.inner.registry
    }

    /// The plugin context for a device, for calls made outside a session.
    pub async fn context(&self, device_id: &str) -> Result<PluginContext> {
        let device =
            self.device(device_id).await.with_context(|| format!("unknown device {device_id}"))?;
        Ok(self.inner.context(device))
    }
}

struct Inner {
    config: Arc<Config>,
    services: Arc<DesktopServices>,
    registry: Arc<PluginRegistry>,
    trust: Arc<TrustStore>,
    certificate: Certificate,
    identity: Identity,
    devices: RwLock<HashMap<String, Arc<RemoteDevice>>>,
    connecting: Mutex<HashSet<String>>,
    sessions: Mutex<HashMap<String, Session>>,
    broadcast: broadcast::Sender<ManagerEvent>,
    events: MAsyncTx<mpmc::Array<ManagerEvent>>,
    commands: MAsyncTx<mpmc::Array<ManagerCommand>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagerInner")
            .field("device_id", &self.config.device.id)
            .finish_non_exhaustive()
    }
}

impl Inner {
    fn context(&self, device: Arc<RemoteDevice>) -> PluginContext {
        PluginContext::new(device, self.config.clone(), self.services.clone(), self.events.clone())
    }

    async fn emit(&self, event: ManagerEvent) {
        let _ = self.broadcast.send(event);
    }

    async fn snapshot(&self, device: &RemoteDevice) -> DeviceSnapshot {
        DeviceSnapshot {
            id: device.id().await,
            name: device.name().await,
            device_type: device.device_type().await,
            state: device.state().await.as_str().to_string(),
            paired: device.is_paired().await,
            verification_key: device.verification_key().await.map(|key| key.as_str().to_string()),
            last_seen: device.last_seen(),
            capabilities: device.identity().await.incoming_capabilities,
        }
    }

    async fn upsert(&self, identity: &Identity) -> Arc<RemoteDevice> {
        let mut devices = self.devices.write().await;
        if let Some(existing) = devices.get(&identity.device_id) {
            let existing = existing.clone();
            drop(devices);
            existing.set_identity(identity.clone()).await;
            return existing;
        }

        let device = RemoteDevice::new(identity.clone(), PeerCertificate::default()).shared();
        devices.insert(identity.device_id.clone(), device.clone());
        drop(devices);
        self.emit(ManagerEvent::DeviceAdded(self.snapshot(&device).await)).await;
        device
    }

    async fn connect_peer(self: &Arc<Self>, peer: DiscoveredPeer) {
        let device_id = peer.identity.device_id.clone();
        if device_id == self.identity.device_id {
            return;
        }

        let device = self.upsert(&peer.identity).await;
        if device.is_connected().await {
            return;
        }
        {
            let mut connecting = self.connecting.lock().await;
            if !connecting.insert(device_id.clone()) {
                return;
            }
        }

        let port = peer.identity.tcp_port.unwrap_or(crate::config::DEFAULT_LISTEN_PORT);
        let address = std::net::SocketAddr::new(peer.address.ip(), port);
        let this = self.clone();
        tokio::spawn(async move {
            // Both devices hear each other's broadcast and would dial at the
            // same time, leaving two connections between the same pair. Only
            // the lexicographically smaller device id dials immediately; the
            // other waits, so usually exactly one connection is made. The
            // delay is short enough not to matter and covers the case where
            // the peer cannot reach us.
            let we_dial_first = this.identity.device_id.as_str() < device_id.as_str();
            if !we_dial_first {
                tokio::time::sleep(DIAL_FALLBACK_DELAY).await;
                if device.is_connected().await {
                    this.connecting.lock().await.remove(&device_id);
                    return;
                }
            }

            tracing::debug!(%address, device = %device_id, "dialling a discovered peer");
            let result = dial(
                address,
                &this.identity,
                &device.identity().await,
                &this.certificate,
                HANDSHAKE_TIMEOUT,
            )
            .await;

            let result = match result {
                Ok((channel, identity)) => {
                    this.install(channel, identity, SessionOrigin::Dialled).await
                }
                Err(error) => Err(error),
            };
            this.connecting.lock().await.remove(&device_id);
            if let Err(error) = result {
                tracing::debug!(%error, %address, "dialling a peer failed");
                this.emit(ManagerEvent::Error {
                    device_id: Some(device_id),
                    message: error.to_string(),
                })
                .await;
            }
        });
    }

    async fn connect_device(self: &Arc<Self>, device_id: String) {
        let Some(device) = self.devices.read().await.get(&device_id).cloned() else {
            self.emit(ManagerEvent::Error {
                device_id: Some(device_id),
                message: "the device is not known".into(),
            })
            .await;
            return;
        };
        let Some(address) = device.address().await else {
            self.emit(ManagerEvent::Error {
                device_id: Some(device_id),
                message: "the device has not been seen on the network".into(),
            })
            .await;
            return;
        };

        let identity = device.identity().await;
        let peer = DiscoveredPeer { address, identity, via_mdns: false };
        self.connect_peer(peer).await;
    }

    async fn install(
        self: &Arc<Self>,
        channel: Channel,
        identity: Identity,
        origin: SessionOrigin,
    ) -> Result<()> {
        let device = self.upsert(&identity).await;

        let known = self.trust.get(&identity.device_id).await?;
        let certificate = channel.certificate.clone();
        if !certificate.is_present() {
            bail!("the peer did not present a certificate");
        }

        let mut verified = true;
        if let Some(known) = &known
            && !known.certificate_matches(&certificate.pem)
        {
            tracing::warn!(
                device = %identity.device_id,
                "the peer presented a different certificate; unpairing"
            );
            verified = false;
            device.set_pairing(PairState::Unpaired).await;
            device.set_verification_key(None).await;
            self.trust.set_paired(&identity.device_id, false).await?;
        }
        device.set_certificate(certificate.clone()).await;
        device.set_certificate_verified(verified).await;

        self.trust.remember(&identity.device_id, &identity.device_name, &certificate.pem).await?;
        self.trust.touch(&identity.device_id, now_ms()).await?;

        if verified && self.trust.is_paired(&identity.device_id).await {
            device.set_pairing(PairState::Paired).await;
        }
        let peer_id = device.id().await;
        device.set_identity(identity).await;

        // A connection is preferred when the smaller device id dialled it;
        // both sides compute that the same way, so both keep the same socket.
        // If the live session is the preferred one, the newcomer is dropped.
        let we_dialled = origin == SessionOrigin::Dialled;
        let preferred = we_dialled == (self.identity.device_id.as_str() < peer_id.as_str());
        let existing_is_preferred = {
            let sessions = self.sessions.lock().await;
            sessions.get(&peer_id).is_some_and(|previous| previous.is_preferred())
        };
        if existing_is_preferred && !preferred {
            tracing::debug!(device = %peer_id, "keeping the existing connection");
            return Ok(());
        }

        // Replace any previous connection to the same device. The replacement
        // starts first, so the device never passes through a disconnected state:
        // the previous session's cleanup sees the new sender and leaves the
        // plugins alone. Closing first would make every broadcast that prompts
        // the peer to dial again look like a disconnect.
        let previous = self.sessions.lock().await.remove(&peer_id);

        let ctx = self.context(device.clone());
        let session = Session::start(
            channel,
            device.clone(),
            ctx,
            self.registry.clone(),
            self.trust.clone(),
            self.certificate.clone(),
            origin,
        )
        .await;
        self.sessions.lock().await.insert(device.id().await, session);
        self.emit(ManagerEvent::DeviceChanged(self.snapshot(&device).await)).await;

        if let Some(previous) = previous {
            previous.close().await;
        }
        Ok(())
    }

    async fn disconnect(&self, device_id: &str) {
        if let Some(session) = self.sessions.lock().await.remove(device_id) {
            session.close().await;
        }
        if let Some(device) = self.devices.read().await.get(device_id).cloned() {
            device.disconnect().await;
            self.emit(ManagerEvent::DeviceChanged(self.snapshot(&device).await)).await;
        }
    }

    async fn pair(self: &Arc<Self>, device_id: &str) -> Result<()> {
        let device = self.device(device_id).await?;
        if !device.is_connected().await {
            bail!("the device is not connected");
        }
        let timestamp = now_secs();
        let key = VerificationKey::compute(
            &self.certificate.public_key_der()?,
            &device.certificate().await.public_key_der,
            timestamp,
            crate::config::PROTOCOL_VERSION,
        );

        device.set_pairing(PairState::Requested).await;
        device.set_pairing_timestamp(Some(timestamp)).await;
        device.set_verification_key(Some(key.clone())).await;

        let packet = Packet::from_serializable(
            "kdeconnect.pair",
            &braid_proto::Pair { pair: true, timestamp: Some(timestamp) },
        )?;
        device.send(packet).await?;

        self.emit(ManagerEvent::PairRequested {
            device_id: device_id.to_string(),
            device_name: device.name().await,
            verification_key: key.as_str().to_string(),
        })
        .await;
        self.emit(ManagerEvent::DeviceChanged(self.snapshot(&device).await)).await;
        Ok(())
    }

    async fn accept_pairing(self: &Arc<Self>, device_id: &str) -> Result<()> {
        let device = self.device(device_id).await?;
        device.set_pairing(PairState::Paired).await;
        device.send_pair(true).await?;
        self.trust.set_paired(device_id, true).await?;
        // Plugins skipped their opening requests while the device was
        // unpaired. Now that the trust decision is in, let them advertise.
        self.registry.connected(&self.context(device.clone())).await;
        self.emit(ManagerEvent::PairingFinished { device_id: device_id.to_string(), paired: true })
            .await;
        self.emit(ManagerEvent::DeviceChanged(self.snapshot(&device).await)).await;
        Ok(())
    }

    async fn reject_pairing(self: &Arc<Self>, device_id: &str) -> Result<()> {
        let device = self.device(device_id).await?;
        device.send_pair(false).await.ok();
        device.set_pairing(PairState::Unpaired).await;
        device.set_verification_key(None).await;
        self.emit(ManagerEvent::PairingFinished {
            device_id: device_id.to_string(),
            paired: false,
        })
        .await;
        Ok(())
    }

    async fn unpair(self: &Arc<Self>, device_id: &str) -> Result<()> {
        let device = self.device(device_id).await?;
        device.send_pair(false).await.ok();
        device.set_pairing(PairState::Unpaired).await;
        device.set_verification_key(None).await;
        self.trust.set_paired(device_id, false).await?;
        let ctx = self.context(device.clone());
        self.registry.unpaired(&ctx).await;
        self.emit(ManagerEvent::Unpaired { device_id: device_id.to_string() }).await;
        self.emit(ManagerEvent::DeviceChanged(self.snapshot(&device).await)).await;
        Ok(())
    }

    async fn device(self: &Arc<Self>, device_id: &str) -> Result<Arc<RemoteDevice>> {
        self.devices
            .read()
            .await
            .get(device_id)
            .cloned()
            .with_context(|| format!("unknown device {device_id}"))
    }
}

/// Owns the transport, the session map and the command loop.
#[derive(Debug)]
pub struct DeviceManager {
    inner: Arc<Inner>,
    transport: Transport,
    // MPMC rather than MPSC: the manager is borrowed immutably across awaits,
    // so its receivers must be `Sync`. Crossfire's MPSC receiver is single-owner
    // and deliberately not `Sync`; the MPMC one costs little here.
    events: MAsyncRx<mpmc::Array<ManagerEvent>>,
    commands: MAsyncRx<mpmc::Array<ManagerCommand>>,
}

impl DeviceManager {
    /// Load the certificate and trust store, bind the listener and start
    /// discovering.
    pub async fn start(config: Config, services: DesktopServices) -> Result<(Self, ManagerHandle)> {
        // Crossfire's lock-free queues spin before yielding; on a single-core
        // host (a VM or CI runner) yielding is the better default.
        crossfire::detect_backoff_cfg();
        let config = Arc::new(config);
        let certificate = Certificate::load_or_generate(&config).await?;
        // Plugins open payload connections (file transfers, notification icons)
        // with this identity, so it has to be in place before any of them run.
        services.set_certificate(certificate.clone());
        let trust = Arc::new(TrustStore::from_config(&config));
        let registry = Arc::new(PluginRegistry::builtin(&config));

        let (incoming, outgoing) = registry.capabilities();
        let mut identity = Identity::new(
            config.device.id.clone(),
            config.device.name.clone(),
            DeviceType::new(config.device.kind.as_str()),
            incoming,
            outgoing,
        );
        identity.tcp_port = Some(config.listen_port);

        let transport =
            Transport::start(identity.clone(), certificate.clone(), config.listen_port).await?;
        if !config.discoverable {
            transport.set_announcing(false).await?;
        }

        let (events, events_rx) = mpmc::bounded_async(128);
        let (broadcast, _) = broadcast::channel(256);
        let (commands, commands_rx) = mpmc::bounded_async(64);
        let inner = Arc::new(Inner {
            config: config.clone(),
            services: Arc::new(services),
            registry,
            trust: trust.clone(),
            certificate,
            identity,
            devices: RwLock::new(HashMap::new()),
            connecting: Mutex::new(HashSet::new()),
            sessions: Mutex::new(HashMap::new()),
            broadcast,
            events,
            commands: commands.clone(),
        });

        // Remember paired devices so they appear before they connect. Unpaired
        // records stay on disk but are not promoted to devices until they
        // connect again: they include one-off probes and are never shown.
        for known in trust.all().await?.into_iter().filter(|known| known.paired) {
            let identity = Identity::new(
                known.id.clone(),
                known.name.clone(),
                DeviceType::default(),
                Vec::new(),
                Vec::new(),
            );
            let device = RemoteDevice::new(
                identity,
                PeerCertificate {
                    pem: known.certificate.clone(),
                    fingerprint: known.fingerprint().unwrap_or_default(),
                    public_key_der: Vec::new(),
                },
            )
            .shared();
            device.set_pairing(PairState::Paired).await;
            device.set_last_seen(known.last_seen);
            inner.devices.write().await.insert(known.id, device);
        }

        let handle = ManagerHandle { inner: inner.clone() };
        Ok((Self { inner, transport, events: events_rx, commands: commands_rx }, handle))
    }

    /// Run until the shutdown command arrives.
    pub async fn run(mut self) -> Result<()> {
        self.inner
            .emit(ManagerEvent::DeviceAdded(DeviceSnapshot {
                id: self.inner.config.device.id.clone(),
                name: self.inner.config.device.name.clone(),
                device_type: self.inner.config.device.kind.as_str().to_string(),
                state: "local".into(),
                paired: true,
                verification_key: None,
                last_seen: now_ms(),
                capabilities: self.inner.identity.incoming_capabilities.clone(),
            }))
            .await;

        loop {
            tokio::select! {
                event = self.transport.next() => {
                    let Some(event) = event else { break };
                    self.handle_transport(event).await;
                }
                Ok(event) = self.events.recv() => {
                    let _ = self.inner.broadcast.send(event);
                }
                Ok(command) = self.commands.recv() => {
                    if matches!(command, ManagerCommand::Shutdown) {
                        break;
                    }
                    if let Err(error) = self.handle_command(command).await {
                        self.inner.emit(ManagerEvent::Error {
                            device_id: None,
                            message: error.to_string(),
                        }).await;
                    }
                }
            }
        }

        let sessions: Vec<Session> =
            self.inner.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.close().await;
        }
        self.transport.shutdown().await;
        Ok(())
    }

    async fn handle_transport(&mut self, event: TransportEvent) {
        match event {
            TransportEvent::Peer(peer) => {
                self.inner.connect_peer(*peer).await;
            }
            TransportEvent::Inbound { channel, identity } => {
                if let Err(error) =
                    self.inner.install(*channel, *identity, SessionOrigin::Accepted).await
                {
                    tracing::info!(%error, "an inbound connection failed");
                }
            }
            TransportEvent::Rejected { address, reason } => {
                tracing::debug!(%address, %reason, "refused an inbound connection");
            }
        }
    }

    async fn handle_command(&mut self, command: ManagerCommand) -> Result<()> {
        match command {
            ManagerCommand::Shutdown => Ok(()),
            ManagerCommand::Connect(device_id) => {
                self.inner.connect_device(device_id).await;
                Ok(())
            }
            ManagerCommand::Disconnect(device_id) => {
                self.inner.disconnect(&device_id).await;
                Ok(())
            }
            ManagerCommand::Pair(device_id) => self.inner.pair(&device_id).await,
            ManagerCommand::AcceptPair(device_id) => self.inner.accept_pairing(&device_id).await,
            ManagerCommand::RejectPair(device_id) => self.inner.reject_pairing(&device_id).await,
            ManagerCommand::Unpair(device_id) => self.inner.unpair(&device_id).await,
            ManagerCommand::Ping { device_id, message } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::ping::PingPlugin>("ping")
                    .context("the ping plugin is disabled")?
                    .send(&ctx, message)
                    .await
            }
            ManagerCommand::Ring(device_id) => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::findmyphone::FindMyPhonePlugin>("findmyphone")
                    .context("the find-my-phone plugin is disabled")?
                    .ring(&ctx)
                    .await
            }
            ManagerCommand::MuteCall(device_id) => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::telephony::TelephonyPlugin>("telephony")
                    .context("the telephony plugin is disabled")?
                    .mute(&ctx)
                    .await
            }
            ManagerCommand::ShareText { device_id, text } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::share::SharePlugin>("share")
                    .context("the share plugin is disabled")?
                    .share_text(&ctx, text)
                    .await
            }
            ManagerCommand::ShareUrl { device_id, url } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::share::SharePlugin>("share")
                    .context("the share plugin is disabled")?
                    .share_url(&ctx, url)
                    .await
            }
            ManagerCommand::ShareFile { device_id, path } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::share::SharePlugin>("share")
                    .context("the share plugin is disabled")?
                    .share_file(&ctx, path)
                    .await
            }
            ManagerCommand::ShareFiles { device_id, paths } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::share::SharePlugin>("share")
                    .context("the share plugin is disabled")?
                    .share_files(&ctx, paths)
                    .await
            }
            ManagerCommand::PublishClipboard(content) => {
                let Some(plugin) =
                    self.inner.registry.get::<plugins::clipboard::ClipboardPlugin>("clipboard")
                else {
                    return Ok(());
                };
                let ctxs = self.contexts().await;
                plugin.publish(&self.inner.services, &ctxs, content).await;
                Ok(())
            }
            ManagerCommand::PublishNotification(notification) => {
                let Some(plugin) = self
                    .inner
                    .registry
                    .get::<plugins::notification::NotificationPlugin>("notification")
                else {
                    return Ok(());
                };
                for ctx in self.contexts().await {
                    if let Err(error) = plugin.publish(&ctx, &notification).await {
                        tracing::debug!(%error, id = %notification.id, "mirroring a notification failed");
                    }
                }
                Ok(())
            }
            ManagerCommand::WithdrawNotification(id) => {
                let Some(plugin) = self
                    .inner
                    .registry
                    .get::<plugins::notification::NotificationPlugin>("notification")
                else {
                    return Ok(());
                };
                for ctx in self.contexts().await {
                    if let Err(error) = plugin.publish_cancel(&ctx, &id).await {
                        tracing::debug!(%error, %id, "withdrawing a notification failed");
                    }
                }
                Ok(())
            }
            ManagerCommand::ReplyNotification { device_id, request_reply_id, message } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::notification::NotificationPlugin>("notification")
                    .context("the notification plugin is disabled")?
                    .reply(&ctx, request_reply_id, message)
                    .await
            }
            ManagerCommand::InvokeNotificationAction { device_id, id, key } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::notification::NotificationPlugin>("notification")
                    .context("the notification plugin is disabled")?
                    .invoke_action(&ctx, id, key)
                    .await
            }
            ManagerCommand::DismissNotification { device_id, id } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::notification::NotificationPlugin>("notification")
                    .context("the notification plugin is disabled")?
                    .dismiss(&ctx, id)
                    .await
            }
            ManagerCommand::RequestNotifications(device_id) => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::notification::NotificationPlugin>("notification")
                    .context("the notification plugin is disabled")?
                    .request_all(&ctx)
                    .await
            }
            ManagerCommand::SendSms { device_id, address, body } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::sms::SmsPlugin>("sms")
                    .context("the SMS plugin is disabled")?
                    .send(&ctx, address, body)
                    .await
            }
            ManagerCommand::RequestConversations(device_id) => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::sms::SmsPlugin>("sms")
                    .context("the SMS plugin is disabled")?
                    .request_conversations(&ctx)
                    .await
            }
            ManagerCommand::RequestConversation { device_id, thread_id } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::sms::SmsPlugin>("sms")
                    .context("the SMS plugin is disabled")?
                    .request_conversation(&ctx, &thread_id)
                    .await
            }
            ManagerCommand::Mpris { device_id, request } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::mpris::MprisPlugin>("mpris")
                    .context("the media plugin is disabled")?
                    .request(&ctx, *request)
                    .await
            }
            ManagerCommand::PublishMpris { state } => {
                let Some(plugin) = self.inner.registry.get::<plugins::mpris::MprisPlugin>("mpris")
                else {
                    return Ok(());
                };
                let contexts = self.contexts().await;
                plugin.publish(&contexts, &state).await;
                Ok(())
            }
            ManagerCommand::PublishMprisPlayers(players) => {
                let Some(plugin) = self.inner.registry.get::<plugins::mpris::MprisPlugin>("mpris")
                else {
                    return Ok(());
                };
                let contexts = self.contexts().await;
                plugin.publish_players(&contexts, players).await;
                Ok(())
            }
            ManagerCommand::LocalSystemVolume { name, volume, muted, default } => {
                let sinks = self.inner.services.sinks.sinks().await?;
                if !sinks.iter().any(|sink| sink.name == name) {
                    bail!("no audio sink named {name:?}");
                }
                if let Some(volume) = volume {
                    self.inner.services.sinks.set_volume(&name, volume).await?;
                }
                if let Some(muted) = muted {
                    self.inner.services.sinks.set_muted(&name, muted).await?;
                }
                if default {
                    self.inner.services.sinks.set_default_sink(&name).await?;
                }
                Ok(())
            }
            ManagerCommand::RemoteSystemVolume { device_id, name, volume, muted, default } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::systemvolume::SystemVolumePlugin>("systemvolume")
                    .context("the system-volume plugin is disabled")?
                    .control_remote(&ctx, name, volume, muted, default)
                    .await
            }
            ManagerCommand::RequestRemoteSinks(device_id) => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::systemvolume::SystemVolumePlugin>("systemvolume")
                    .context("the system-volume plugin is disabled")?
                    .request_remote(&ctx)
                    .await
            }
            ManagerCommand::PublishSinkList(sinks) => {
                let Some(plugin) = self
                    .inner
                    .registry
                    .get::<plugins::systemvolume::SystemVolumePlugin>("systemvolume")
                else {
                    return Ok(());
                };
                plugin.publish_list(&self.contexts().await, sinks).await;
                Ok(())
            }
            ManagerCommand::PublishSinkUpdate(sink) => {
                let Some(plugin) = self
                    .inner
                    .registry
                    .get::<plugins::systemvolume::SystemVolumePlugin>("systemvolume")
                else {
                    return Ok(());
                };
                plugin.publish_update(&self.contexts().await, sink).await;
                Ok(())
            }
            ManagerCommand::RunCommand { device_id, key } => {
                let ctx = self.context_for(&device_id).await?;
                self.inner
                    .registry
                    .get::<plugins::runcommand::RunCommandPlugin>("runcommand")
                    .context("the run-command plugin is disabled")?
                    .run(&ctx, key)
                    .await
            }
            ManagerCommand::Broadcast { address } => match address {
                Some(address) => self.transport.announce_to(address).await,
                None => self.transport.announce().await,
            },
            ManagerCommand::SetDiscoverable(discoverable) => {
                self.transport.set_announcing(discoverable).await
            }
            ManagerCommand::SetCommands(commands) => {
                *self.inner.services.commands.write().await = commands.clone();
                // The configuration is reread rather than cloned from the
                // startup snapshot: a name, discovery or clipboard change
                // saved earlier in this session must not be overwritten.
                let mut config = Config::load_or_create_in(self.inner.config.config_dir.clone())
                    .await
                    .context("reloading the configuration")?;
                config.commands = commands;
                config.save().await.context("saving the command list")?;
                for ctx in self.contexts().await {
                    if let Some(plugin) = self
                        .inner
                        .registry
                        .get::<plugins::runcommand::RunCommandPlugin>("runcommand")
                        && plugin.advertise(&ctx).await.is_err()
                    {
                        let device_id = ctx.device_id().await;
                        tracing::debug!(device = %device_id, "re-advertising commands failed");
                    }
                }
                Ok(())
            }
            ManagerCommand::Sftp { device_id, start } => {
                let ctx = self.context_for(&device_id).await?;
                let plugin = self
                    .inner
                    .registry
                    .get::<plugins::sftp::SftpPlugin>("sftp")
                    .context("the SFTP plugin is disabled")?;
                if start { plugin.start(&ctx).await } else { plugin.stop(&ctx).await }
            }
        }
    }

    async fn context_for(&self, device_id: &str) -> Result<PluginContext> {
        let device = self.inner.device(device_id).await?;
        Ok(self.inner.context(device))
    }

    async fn contexts(&self) -> Vec<PluginContext> {
        self.inner
            .devices
            .read()
            .await
            .values()
            .cloned()
            .map(|device| self.inner.context(device))
            .collect()
    }
}

/// How long the manager waits for a device to answer a pairing request.
pub const PAIRING_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a device waits before dialling a peer that should have dialled it.
///
/// Both devices hear each other's announcement, so the smaller device id dials
/// straight away and the other waits this long before trying as well. That
/// keeps a single connection in the common case and still connects when the
/// smaller device cannot reach the bigger one.
const DIAL_FALLBACK_DELAY: Duration = Duration::from_secs(3);

#[cfg(test)]
mod tests {
    use super::*;

    async fn config() -> Config {
        let dir = std::env::temp_dir().join(format!(
            "braid-manager-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut config = Config::load_or_create_in(dir).await.unwrap();
        // Tests run in parallel and the protocol port is fixed, so let the
        // kernel pick one.
        config.listen_port = 0;
        config
    }

    /// Starts a manager and returns it with a handle whose event subscription
    /// is already live, so the opening `DeviceAdded` cannot be missed.
    #[tokio::test]
    async fn starts_and_shuts_down() {
        let config = config().await;
        let services =
            DesktopServices::null(std::env::temp_dir().join("braid-manager-test")).await.unwrap();
        let (manager, handle) = DeviceManager::start(config, services).await.unwrap();
        let mut events = handle.subscribe();
        let runner = tokio::spawn(manager.run());

        let local = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the manager should announce itself")
            .unwrap();
        assert!(matches!(local, ManagerEvent::DeviceAdded(_)));

        handle.command(ManagerCommand::Shutdown).await.unwrap();
        let joined = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .expect("the manager should stop")
            .unwrap();
        assert!(joined.is_ok());
    }

    #[tokio::test]
    async fn unknown_devices_produce_errors() {
        let config = config().await;
        let services =
            DesktopServices::null(std::env::temp_dir().join("braid-manager-test2")).await.unwrap();
        let (manager, handle) = DeviceManager::start(config, services).await.unwrap();
        let mut events = handle.subscribe();
        let runner = tokio::spawn(manager.run());

        let local = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the manager should announce itself")
            .unwrap();
        assert!(matches!(local, ManagerEvent::DeviceAdded(_)));

        handle
            .command(ManagerCommand::Ping { device_id: "nope".into(), message: None })
            .await
            .unwrap();
        // Tests in this binary run in parallel and announce themselves on the
        // discovery port, so a `DeviceAdded` may arrive before the error. The
        // command's failure is what this test is about.
        let event = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let event = events.recv().await.unwrap();
                if matches!(event, ManagerEvent::Error { .. }) {
                    break event;
                }
            }
        })
        .await
        .expect("an error event");
        assert!(matches!(event, ManagerEvent::Error { .. }));

        handle.command(ManagerCommand::Shutdown).await.unwrap();
        let joined = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .expect("the manager should stop")
            .unwrap();
        assert!(joined.is_ok());
    }

    #[tokio::test]
    async fn snapshots_include_remembered_devices() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::load_or_create_in(dir.path()).await.unwrap();
        config.listen_port = 0;
        config.discoverable = false;
        let store = TrustStore::from_config(&config);
        let id = "0123456789abcdef0123456789abcdef";
        store.remember(id, "Test Phone", "").await.unwrap();
        store.set_paired(id, true).await.unwrap();
        let probe = "11111111111111111111111111111111";
        store.remember(probe, "Probe", "").await.unwrap();

        let services =
            DesktopServices::null(std::env::temp_dir().join("braid-manager-test3")).await.unwrap();
        let (manager, handle) = DeviceManager::start(config, services).await.unwrap();
        let snapshots = handle.snapshots().await;
        let phone = snapshots.iter().find(|snapshot| snapshot.id == id).expect("the phone");
        assert_eq!(phone.name, "Test Phone");
        assert!(phone.paired);
        assert_eq!(phone.state, "disconnected");
        assert!(snapshots.iter().all(|snapshot| snapshot.id != probe));

        handle.command(ManagerCommand::Shutdown).await.unwrap();
        let runner = tokio::spawn(manager.run());
        let joined = tokio::time::timeout(Duration::from_secs(5), runner)
            .await
            .expect("the manager should stop")
            .unwrap();
        assert!(joined.is_ok());
    }

    #[test]
    fn device_configs_validate() {
        let device = crate::config::DeviceConfig::generate();
        assert!(device.validate().is_ok());
        assert_eq!(crate::config::DeviceKind::default().as_str(), "desktop");
    }
}
