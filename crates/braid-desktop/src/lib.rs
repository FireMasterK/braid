//! Linux desktop integrations used by braid's plugins.
//!
//! Everything here sits behind a trait or a small store so `braid-core` can be
//! exercised in tests without a session bus, UPower, PulseAudio or Mutter. Each
//! provider has an "unavailable" implementation that degrades gracefully rather
//! than failing to start, because braid must run on machines that are missing
//! any given desktop service.

pub mod mpris;
pub mod notification;
pub mod remote_input;
pub mod screensaver;
pub mod session;
pub mod sms;
pub mod systemvolume;
pub mod tablet;
pub mod upower;

pub use mpris::{
    MPRIS_PATH, MprisEvent, MprisService, MprisWatcher, PlayerState, RemotePlayer,
    remote_player_bus_name,
};
pub use notification::{
    Action, DEFAULT_NOTIFICATION_SOUND, DisplayNotification, MirroredNotification, MonitorEvent,
    NotificationIcon, NotificationMonitor, NotificationSender, icon_from_hints, parse_message,
};
pub use remote_input::{
    AutoRemoteInput, MutterRemoteInput, NullRemoteInput, RemoteInput, YdotoolRemoteInput,
};
pub use screensaver::{
    FreedesktopScreensaver, NullScreensaver, ScreensaverInhibitor, screensaver_inhibitor,
};
pub use session::{LogindSessionLock, NullSessionLock, SessionLock, session_lock};
pub use sms::{
    Contact, Conversation, Message, MessageRange, PENDING_MESSAGE_PREFIX, Store as MessageStore,
    contacts_from_vcards, index_by_name, normalise_address, parse_vcard,
};
pub use systemvolume::{NullSinks, PactlSinks, Sink, SinkEvent, SinkProvider, SinkWatcher};
pub use tablet::{
    NullTablet, TabletEvent, TabletInjector, TabletSession, TabletTool, UinputTablet,
};
pub use upower::{BatteryProvider, BatteryState, NullBattery, UPowerBattery, upower_battery};

// The input event types live in `braid-proto`; re-export them so callers only
// need this crate.
pub use braid_proto::{InputEvent, Modifiers, PointerButton};
