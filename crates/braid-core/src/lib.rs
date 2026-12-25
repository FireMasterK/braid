//! Braid's protocol engine: trust, transport, sessions, plugins.

pub mod config;
pub mod device;
pub mod manager;
pub mod pairing;
pub mod plugin;
pub mod plugin_registry;
pub mod plugins;
pub mod random;
pub mod services;
pub mod session;
pub mod transfer;
pub mod transport;
pub mod trust;

pub use config::{
    CallPolicies, ClipboardConfig, Config, DeviceConfig, DeviceKind, TelephonyConfig, VolumeAction,
};
pub use device::{DeviceState, RemoteDevice};
pub use manager::{DeviceManager, DeviceSnapshot, ManagerCommand, ManagerEvent, ManagerHandle};
pub use pairing::{PairState, VerificationKey};
pub use plugin::{Plugin, PluginContext, PluginMetadata};
pub use plugin_registry::PluginRegistry;
pub use services::{
    ClipboardBridge, ClipboardContent, DesktopServices, LocalCommand, NotificationBridge,
    NotificationView, NullClipboard,
};
pub use session::{Session, SessionOrigin};
pub use transport::{
    Channel, ChannelReceiver, ChannelSender, DiscoveredPeer, Discovery, Transport, TransportEvent,
};
pub use trust::{Certificate, TrustStore, TrustedDevice};
