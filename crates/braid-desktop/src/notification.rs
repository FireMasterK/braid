//! Notification mirroring to and from the phone.
//!
//! Desktop-to-phone mirroring needs to see other applications' notifications
//! without being the notification server. The supported way to do that is
//! `org.freedesktop.DBus.Monitoring.BecomeMonitor`, which turns a dedicated
//! connection into an eavesdropper; that connection can no longer make method
//! calls, so it is separate from the one used to show notifications.
//!
//! The monitor watches both notification entry points (`org.freedesktop.
//! Notifications.Notify` and `org.gtk.Notifications.AddNotification`) and the
//! corresponding removal paths, so a notification dismissed on the desktop is
//! withdrawn on the phone as well.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use futures::StreamExt;
use zbus::message::Type as MessageType;
use zbus::{Connection, Message, MessageStream};
use zbus::{OwnedVariant, Variant};

/// The sound GNOME uses for an incoming instant message.
///
/// The notification protocol has no sound field, so the desktop plays its own
/// sound unless the phone marked the notification silent.
pub const DEFAULT_NOTIFICATION_SOUND: &str = "message-new-instant";

/// A hint marking a notification as raised by braid itself.
///
/// The monitor sees every `Notify` on the bus, including braid's own
/// notifications. That matters most when the Shell extension is absent: a
/// phone notification is then shown through the freedesktop server with the
/// phone application's name, so the monitor cannot recognise it by name. The
/// marker keeps that notification from being mirrored straight back to the
/// phone that sent it, which would show the same message twice.
const BRAID_ORIGIN_HINT: &str = "x-braid-origin";

/// An action button on a mirrored notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    /// Identifier echoed back when the button is pressed.
    pub key: String,
    /// Button label.
    pub label: String,
}

/// An icon attached to a notification.
///
/// Themed names are resolved against the desktop's icon directories before a
/// notification is mirrored, because the protocol only carries image bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationIcon {
    /// A name looked up in the icon theme, e.g. `dialog-information`.
    Themed(String),
    /// An already-absolute path, e.g. from the `image-path` hint.
    File(PathBuf),
    /// Raw image bytes (PNG, usually).
    Bytes(Vec<u8>),
}

/// Escape text for a notification server that reads the body as Pango markup.
///
/// GNOME's freedesktop daemon sets `useBodyMarkup` on every notification it
/// receives, so a filename with an `&` or a message with a `<` would otherwise
/// vanish or be interpreted as markup.
pub fn escape_markup(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

impl NotificationIcon {
    /// Resolve a themed icon against the user's icon directories.
    ///
    /// Returns `None` when neither an absolute path nor a themed file can be
    /// found; the peer then falls back to its own icon for the application.
    ///
    /// Only PNG files are considered. The phone's decoder cannot read SVG, so
    /// advertising an SVG icon leaves the phone showing a blank square.
    pub fn resolve(name: &str) -> Option<Self> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        if let Some(path) = file_url_path(name) {
            return path.exists().then_some(Self::File(path));
        }
        let direct = Path::new(name);
        if direct.is_absolute() {
            return direct.exists().then(|| Self::File(direct.to_path_buf()));
        }

        resolved_icon(name).map(Self::File)
    }

    /// The file the icon can be read from, when it is not already in memory.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::File(path) => Some(path),
            _ => None,
        }
    }
}

/// Write notification image bytes to a file for the `image-path` hint.
///
/// The path is derived from the bytes, so a caller who rings twice reuses one
/// file and the directory never holds more images than distinct photos this
/// session. It lives under the runtime directory, which the session removes on
/// logout, so nothing accumulates across boots.
fn image_file(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.is_empty() {
        return None;
    }
    // FNV-1a: the name only has to avoid collisions between contact photos,
    // not resist an attacker, so a dependency-free hash is enough.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let root =
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let directory = root.join("braid/call-icons");
    std::fs::create_dir_all(&directory).ok()?;
    let path = directory.join(format!("{hash:016x}.img"));
    if !path.exists() {
        // Write beside the target and rename, so the notification server never
        // reads a partially written image. A second writer of the same photo
        // loses the race harmlessly.
        let temporary = directory.join(format!("{hash:016x}.{}.tmp", std::process::id()));
        std::fs::write(&temporary, bytes).ok()?;
        if std::fs::rename(&temporary, &path).is_err() {
            let _ = std::fs::remove_file(&temporary);
            if !path.exists() {
                return None;
            }
        }
    }
    Some(path)
}

/// Look up a themed icon name once, then reuse the answer.
///
/// Notifications arrive in bursts and every lookup walks the icon
/// directories, so the cache keeps mirroring from turning into a filesystem
/// crawl.
fn resolved_icon(name: &str) -> Option<PathBuf> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<PathBuf>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().ok().and_then(|cache| cache.get(name).cloned()) {
        return cached;
    }

    let resolved = find_icon_file(name);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(name.to_owned(), resolved.clone());
    }
    resolved
}

/// The name an application id should be shown under.
///
/// GNotification carries a desktop id (`org.gnome.Nautilus`), which is not
/// what a person wants to read on their phone; the desktop entry's `Name` is.
/// Falls back to the id when no entry can be read.
fn application_name(app_id: &str) -> String {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(name) = cache.lock().ok().and_then(|cache| cache.get(app_id).cloned()) {
        return name;
    }

    let file = format!("{app_id}.desktop");
    let mut directories = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        directories.push(PathBuf::from(data_home));
    } else if let Some(home) = std::env::var_os("HOME") {
        directories.push(PathBuf::from(home).join(".local/share"));
    }
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_owned());
    directories.extend(data_dirs.split(':').filter(|dir| !dir.is_empty()).map(PathBuf::from));

    let mut name = app_id.to_owned();
    for directory in directories {
        let Ok(contents) = std::fs::read_to_string(directory.join("applications").join(&file))
        else {
            continue;
        };
        if let Some(entry) = contents.lines().find_map(|line| line.strip_prefix("Name=")) {
            let entry = entry.trim();
            if !entry.is_empty() {
                name = entry.to_owned();
            }
            break;
        }
    }

    if let Ok(mut cache) = cache.lock() {
        cache.insert(app_id.to_owned(), name.clone());
    }
    name
}

/// The icon file for a name, trying the icon themes before the legacy pixmaps
/// directory.
///
/// Theme precedence follows the desktop's own `index.theme` order closely
/// enough for a notification icon: the current theme's hicolor fallback first,
/// then every installed theme, then pixmaps.
fn find_icon_file(name: &str) -> Option<PathBuf> {
    // A name that already carries an extension is a filename, not a theme
    // entry; strip it so `firefox.png` and `firefox` resolve the same way.
    let stem = name.rsplit_once('.').map_or(name, |(stem, extension)| {
        if extension.eq_ignore_ascii_case("png") { stem } else { name }
    });

    const SIZES: [&str; 9] =
        ["512x512", "256x256", "192x192", "128x128", "96x96", "64x64", "48x48", "32x32", "24x24"];
    const CONTEXTS: [&str; 7] =
        ["apps", "notifications", "devices", "status", "actions", "places", "mimetypes"];

    for base in icon_base_dirs() {
        let Ok(entries) = std::fs::read_dir(base.join("icons")) else {
            continue;
        };
        let themes: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.path())
            .collect();

        for theme in themes {
            for size in SIZES {
                for context in CONTEXTS {
                    let path = theme.join(size).join(context).join(format!("{stem}.png"));
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
            // Some themes keep symbolic or scalable icons at the top of a
            // context.
            for context in CONTEXTS {
                let path = theme.join(context).join(format!("{stem}.png"));
                if path.is_file() {
                    return Some(path);
                }
                let path =
                    theme.join("symbolic").join(context).join(format!("{stem}-symbolic.png"));
                if path.is_file() {
                    return Some(path);
                }
            }
        }

        for directory in [base.join("pixmaps"), base.join("icons")] {
            let path = directory.join(format!("{stem}.png"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// Decode a `file://` URL, including percent escapes.
fn file_url_path(url: &str) -> Option<PathBuf> {
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "file" {
        return None;
    }
    parsed.to_file_path().ok()
}

fn icon_base_dirs() -> Vec<PathBuf> {
    let mut bases = Vec::new();
    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME") {
        bases.push(PathBuf::from(data_home));
    } else if let Some(home) = std::env::var_os("HOME") {
        bases.push(PathBuf::from(home).join(".local/share"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    bases.extend(data_dirs.split(':').filter(|dir| !dir.is_empty()).map(PathBuf::from));
    bases
}

/// A notification seen on the desktop, ready to be forwarded to the phone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirroredNotification {
    /// Application name, used as the phone notification's title.
    pub app_name: String,
    /// Notification id. `org.gtk.Notifications` ids are namespaced with the
    /// application id so two applications cannot collide.
    pub id: String,
    /// Summary line.
    pub summary: String,
    /// Body text.
    pub body: String,
    /// Action buttons.
    pub actions: Vec<Action>,
    /// Hints we can carry across the protocol.
    pub hints: BTreeMap<String, String>,
    /// Whether the notification asked to stay quiet.
    pub silent: bool,
    /// Attached image, when one could be found.
    pub icon: Option<NotificationIcon>,
    /// Urgency, 0 (low) through 2 (critical).
    pub urgency: u8,
    /// Notification category, when the application set one.
    pub category: Option<String>,
    /// Whether the peer may dismiss this notification.
    pub is_clearable: bool,
    /// When the notification was raised, in Unix milliseconds.
    pub time: i64,
}

impl MirroredNotification {
    /// The one-line ticker older peers expect.
    pub fn ticker(&self) -> String {
        if self.body.is_empty() {
            self.summary.clone()
        } else if self.summary.is_empty() {
            self.body.clone()
        } else {
            format!("{}: {}", self.summary, self.body)
        }
    }
}

/// What the monitor saw happen to a desktop notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorEvent {
    /// A notification was raised, or updated.
    Added(MirroredNotification),
    /// A notification was dismissed or expired.
    Removed {
        /// The mirrored notification id.
        id: String,
    },
}

/// Matches the notification entry points and their removal paths.
const MATCH_RULES: [&str; 6] = [
    "type='method_call',interface='org.freedesktop.Notifications',member='Notify'",
    "type='method_call',interface='org.freedesktop.Notifications',member='CloseNotification'",
    "type='method_return',sender='org.freedesktop.Notifications'",
    "type='signal',interface='org.freedesktop.Notifications',member='NotificationClosed'",
    "type='method_call',interface='org.gtk.Notifications',member='AddNotification'",
    "type='method_call',interface='org.gtk.Notifications',member='RemoveNotification'",
];

/// Streams notifications raised and withdrawn by other applications.
#[derive(Debug)]
pub struct NotificationMonitor {
    stream: MessageStream,
    /// Kept alive for as long as the stream is; dropping it closes the monitor.
    _connection: Connection,
    /// Notification-server id to our own stable id.
    server_ids: HashMap<u32, String>,
    /// A `Notify` call's serial to the id we gave the notification and the
    /// notification itself, held until the server's reply supplies the id the
    /// notification can actually be closed with.
    pending: HashMap<std::num::NonZeroU32, (String, MirroredNotification)>,
    /// A counter for notifications raised without a replaces id.
    next_local: Arc<AtomicU64>,
}

impl NotificationMonitor {
    /// Become a monitor for notification calls and removals.
    ///
    /// Fails when the bus policy forbids monitoring; callers should log and
    /// carry on without desktop-to-phone mirroring.
    pub async fn start() -> Result<Self> {
        let connection = Connection::session().await?;
        connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus.Monitoring"),
                "BecomeMonitor",
                &(&MATCH_RULES[..], 0u32),
            )
            .await
            .context("becoming a D-Bus monitor")?;

        let stream = MessageStream::from(connection.clone());
        Ok(Self {
            stream,
            _connection: connection,
            server_ids: HashMap::new(),
            pending: HashMap::new(),
            next_local: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The next change another application made to a notification.
    ///
    /// Returns `None` when the monitor is closed.
    pub async fn next(&mut self) -> Option<MonitorEvent> {
        while let Some(message) = self.stream.next().await {
            let Ok(message) = message else { continue };
            if let Some(event) = self.handle_message(&message) {
                return Some(event);
            }
        }
        None
    }

    fn handle_message(&mut self, message: &Message) -> Option<MonitorEvent> {
        let header = message.header();
        match message.message_type() {
            MessageType::MethodCall => {
                let interface = header.interface()?.as_str();
                let member = header.member()?.as_str();
                match (interface, member) {
                    ("org.freedesktop.Notifications", "Notify") => {
                        let (id, notification) = parse_fdo_notify(message, &self.next_local)?;
                        self.pending.insert(header.primary().serial_num(), (id, notification));
                        // Wait for the server's reply: it supplies the id a
                        // phone dismissal has to name.
                        None
                    }
                    ("org.freedesktop.Notifications", "CloseNotification") => {
                        let id = message.body().deserialize::<u32>().ok()?;
                        let id = self.server_ids.remove(&id)?;
                        Some(MonitorEvent::Removed { id })
                    }
                    ("org.gtk.Notifications", "AddNotification") => {
                        Some(MonitorEvent::Added(parse_gtk_notification(message)?))
                    }
                    ("org.gtk.Notifications", "RemoveNotification") => {
                        let (application, id) =
                            message.body().deserialize::<(String, String)>().ok()?;
                        Some(MonitorEvent::Removed { id: gtk_id(&application, &id) })
                    }
                    _ => None,
                }
            }
            MessageType::MethodReturn => {
                let reply_to = header.reply_serial()?;
                let (_, mut notification) = self.pending.remove(&reply_to)?;
                // An id of 0 means the server declined to show the
                // notification; there is then nothing to track.
                let server_id = message.body().deserialize::<u32>().unwrap_or(0);
                if server_id == 0 {
                    return None;
                }
                // Name the notification by the id the server hands out, so a
                // dismissal coming from the phone can close it.
                let id = format!("fdo|{}|{server_id}", notification.app_name);
                notification.id = id.clone();
                self.server_ids.insert(server_id, id);
                Some(MonitorEvent::Added(notification))
            }
            MessageType::Signal => {
                let interface = header.interface()?.as_str();
                if interface != "org.freedesktop.Notifications"
                    || header.member()?.as_str() != "NotificationClosed"
                {
                    return None;
                }
                let (server_id, _reason) = message.body().deserialize::<(u32, u32)>().ok()?;
                let id = self.server_ids.remove(&server_id)?;
                Some(MonitorEvent::Removed { id })
            }
            MessageType::Error => {
                // The notification was never shown, so there is nothing to
                // name or withdraw.
                if let Some(reply_to) = header.reply_serial() {
                    self.pending.remove(&reply_to);
                }
                None
            }
        }
    }
}

/// Decode a monitored message into a notification, if it adds one.
///
/// Removals need the monitor's id bookkeeping and are handled by
/// [`NotificationMonitor::next`] instead.
pub fn parse_message(message: &Message) -> Option<MirroredNotification> {
    if message.message_type() != MessageType::MethodCall {
        return None;
    }

    let header = message.header();
    let interface = header.interface()?.as_str();
    let member = header.member()?.as_str();

    match (interface, member) {
        ("org.freedesktop.Notifications", "Notify") => {
            parse_fdo_notify(message, &AtomicU64::new(0)).map(|(_, notification)| notification)
        }
        ("org.gtk.Notifications", "AddNotification") => parse_gtk_notification(message),
        _ => None,
    }
}

/// `org.freedesktop.Notifications.Notify(susssasa{sv}i)`.
fn parse_fdo_notify(
    message: &Message,
    next_local: &AtomicU64,
) -> Option<(String, MirroredNotification)> {
    type Args =
        (String, u32, String, String, String, Vec<String>, HashMap<String, OwnedVariant>, i32);

    let (app_name, replaces_id, app_icon, summary, body, actions, hints, _timeout) =
        message.body().deserialize::<Args>().ok()?;

    // Braid's own notifications are shown on the desktop for a phone or for
    // the local session. Mirroring either back to a phone is never right, and
    // for a phone notification it duplicates the message on the phone that
    // sent it. The marker identifies them even when the application name is
    // the phone application's, which is the case for the fallback that shows
    // a phone notification through the desktop server.
    if hint_is_true(&hints, BRAID_ORIGIN_HINT) || is_braid(&app_name) {
        return None;
    }

    let id = if replaces_id != 0 {
        format!("fdo|{app_name}|{replaces_id}")
    } else {
        format!("fdo|{app_name}|{}", next_local.fetch_add(1, Ordering::Relaxed))
    };

    let urgency = hint_u8(&hints, "urgency").unwrap_or(1);
    let category = hint_string(&hints, "category");
    let silent = hint_is_true(&hints, "suppress-sound");
    // `image-data` wins over `image-path` in the freedesktop spec, and GNOME's
    // own daemon accepts the 1.1 spellings and the pre-1.2 `icon_data`.
    let icon = icon_from_hints(&hints, &app_icon);
    let mut mirrored_hints = collect_hints(&hints);
    mirrored_hints.insert("urgency".to_owned(), urgency.to_string());

    // A desktop notification can always be closed by name, and braid learns
    // the server's id from the Notify reply, so the phone may dismiss it.
    let is_clearable = true;

    Some((
        id.clone(),
        MirroredNotification {
            app_name,
            id,
            summary: strip_markup(&summary),
            body: strip_markup(&body),
            actions: pair_actions(&actions),
            hints: mirrored_hints,
            silent,
            icon,
            urgency,
            category,
            is_clearable,
            time: braid_time_ms(),
        },
    ))
}

/// `org.gtk.Notifications.AddNotification(ssa{sv})`.
fn parse_gtk_notification(message: &Message) -> Option<MirroredNotification> {
    let (app_id, id, notification) =
        message.body().deserialize::<(String, String, HashMap<String, OwnedVariant>)>().ok()?;

    let summary = variant_string(notification.get("title")).unwrap_or_default();
    let body = variant_string(notification.get("body")).unwrap_or_default();
    let actions = notification.get("actions").and_then(variant_button_list).unwrap_or_default();
    let priority = variant_string(notification.get("priority"));
    let urgency = match priority.as_deref() {
        Some("high") => 2,
        Some("low") => 0,
        _ => 1,
    };
    let icon = notification
        .get("image")
        .and_then(|value| variant_icon(value))
        .or_else(|| {
            notification
                .get("image-path")
                .and_then(|value| variant_string(Some(value)))
                .and_then(|path| NotificationIcon::resolve(&path))
        })
        .or_else(|| NotificationIcon::resolve(&app_id));

    Some(MirroredNotification {
        app_name: application_name(&app_id),
        id: gtk_id(&app_id, &id),
        summary,
        body,
        actions: pair_actions(&actions),
        hints: collect_hints(&notification),
        // GNotification has no sound-suppression flag; `priority: low` is an
        // urgency, not a request for silence.
        silent: false,
        icon,
        urgency,
        category: variant_string(notification.get("category")),
        is_clearable: true,
        time: braid_time_ms(),
    })
}

/// The stable id for an `org.gtk.Notifications` notification.
fn gtk_id(application: &str, id: &str) -> String {
    format!("gtk|{application}|{id}")
}

/// Notifications whose application name marks them as braid's own.
///
/// This is only a fallback for surfaces that raise a notification without the
/// marker in [`BRAID_ORIGIN_HINT`]. A phone notification shown through the
/// freedesktop server carries the phone application's name, so the name alone
/// cannot identify it.
fn is_braid(app_name: &str) -> bool {
    let name = app_name.to_ascii_lowercase();
    name.contains("braid")
}

/// Convert the flat `["key", "label", ...]` action array into pairs.
fn pair_actions(flat: &[String]) -> Vec<Action> {
    flat.chunks(2)
        .filter_map(|pair| {
            let key = pair.first()?.clone();
            let label = pair.get(1).cloned().unwrap_or_else(|| key.clone());
            Some(Action { key, label })
        })
        .collect()
}

fn collect_hints(hints: &HashMap<String, OwnedVariant>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (key, value) in hints {
        if let Some(text) = variant_string(Some(value)) {
            out.insert(key.clone(), text);
        }
    }
    out
}

fn hint_is_true(hints: &HashMap<String, OwnedVariant>, key: &str) -> bool {
    match hints.get(key).map(|value| &**value) {
        Some(Variant::Bool(value)) => *value,
        Some(Variant::U8(value)) => *value != 0,
        Some(Variant::U32(value)) => *value != 0,
        Some(Variant::I32(value)) => *value != 0,
        _ => false,
    }
}

fn hint_u8(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<u8> {
    match hints.get(key).map(|value| &**value) {
        Some(Variant::U8(value)) => Some(*value),
        Some(Variant::U32(value)) => u8::try_from(*value).ok(),
        Some(Variant::I32(value)) => u8::try_from(*value).ok(),
        _ => None,
    }
}

fn hint_string(hints: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    variant_string(hints.get(key))
}

/// The image a freedesktop notification hints at, if any.
///
/// `image-data` wins over `image-path` in the spec, and GNOME's own daemon
/// accepts the 1.1 spellings and the pre-1.2 `icon_data`. The application icon
/// is the last resort, so a mirrored notification still has a picture.
pub fn icon_from_hints(
    hints: &HashMap<String, OwnedVariant>,
    app_icon: &str,
) -> Option<NotificationIcon> {
    hint_image_data(hints)
        .map(NotificationIcon::Bytes)
        .or_else(|| image_path(hints).and_then(|path| NotificationIcon::resolve(&path)))
        .or_else(|| NotificationIcon::resolve(app_icon))
}

/// The path hint the server should use, accepting the older spellings.
fn image_path(hints: &HashMap<String, OwnedVariant>) -> Option<String> {
    hint_string(hints, "image-path").or_else(|| hint_string(hints, "image_path"))
}

/// Decode an `image-data` hint into PNG bytes.
///
/// The hint is `(iiibiiay)`: width, height, row stride, alpha flag, bits per
/// sample, channel count, then the raw pixels. Phones decode payloads as image
/// files, so the pixels have to be encoded before they can be sent.
fn hint_image_data(hints: &HashMap<String, OwnedVariant>) -> Option<Vec<u8>> {
    let value = hints.get("image-data").or_else(|| hints.get("image_data")).or_else(|| {
        // `icon_data` only applies when the application supplied no path.
        if image_path(hints).is_none() { hints.get("icon_data") } else { None }
    })?;
    let Variant::Structure(structure) = &**value else {
        return None;
    };
    let fields = structure.fields();
    let width = int_field(fields.first()?)?;
    let height = int_field(fields.get(1)?)?;
    let row_stride = int_field(fields.get(2)?)?;
    let bits_per_sample = int_field(fields.get(4)?)?;
    let channels = int_field(fields.get(5)?)?;
    let data = match fields.get(6)? {
        Variant::Array(items) => items
            .iter()
            .map(|item| match item {
                Variant::U8(byte) => Some(*byte),
                _ => None,
            })
            .collect::<Option<Vec<u8>>>()?,
        _ => return None,
    };

    if bits_per_sample != 8 || !(3..=4).contains(&channels) {
        return None;
    }
    encode_png(width, height, row_stride, channels, &data)
}

/// A hint field that could arrive as any of the signed or unsigned widths.
fn int_field(value: &Variant<'_>) -> Option<usize> {
    match value {
        Variant::I32(number) => usize::try_from(*number).ok(),
        Variant::U32(number) => usize::try_from(*number).ok(),
        Variant::I64(number) => usize::try_from(*number).ok(),
        Variant::U64(number) => usize::try_from(*number).ok(),
        Variant::U8(number) => Some(*number as usize),
        Variant::I16(number) => usize::try_from(*number).ok(),
        Variant::U16(number) => Some(*number as usize),
        _ => None,
    }
}

/// Encode raw RGB or RGBA rows as a PNG.
fn encode_png(
    width: usize,
    height: usize,
    row_stride: usize,
    channels: usize,
    data: &[u8],
) -> Option<Vec<u8>> {
    // Notification icons are small. Anything larger is either a bug or an
    // attempt to make braid allocate without bound.
    const MAX_SIDE: usize = 4096;
    const MAX_BYTES: usize = 32 * 1024 * 1024;

    if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE {
        return None;
    }
    let row_bytes = width.checked_mul(channels)?;
    if row_stride < row_bytes || row_stride.checked_mul(height)? > MAX_BYTES {
        return None;
    }
    let mut pixels = Vec::with_capacity(row_bytes.checked_mul(height)?);
    for row in 0..height {
        let start = row.checked_mul(row_stride)?;
        pixels.extend_from_slice(data.get(start..start.checked_add(row_bytes)?)?);
    }

    let color = match channels {
        3 => png::ColorType::Rgb,
        4 => png::ColorType::Rgba,
        _ => return None,
    };
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(
            &mut encoded,
            u32::try_from(width).ok()?,
            u32::try_from(height).ok()?,
        );
        encoder.set_color(color);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&pixels).ok()?;
    }
    Some(encoded)
}

/// Turn Pango/HTML markup into the plain text the notification protocol
/// carries.
///
/// GNOME shows notification bodies with `useBodyMarkup`, so applications write
/// `<b>` and `&amp;`. Phones render plain text and would show the markup
/// literally, which makes a two-line notification look like a pile of angle
/// brackets. Only well-known tags are stripped, so a body containing `5 < 6`
/// survives untouched.
fn strip_markup(text: &str) -> String {
    if !text.contains('<') && !text.contains('&') {
        return text.to_owned();
    }

    const TAGS: [&str; 15] = [
        "a", "b", "big", "br", "i", "p", "s", "small", "span", "sub", "sup", "tt", "u", "em",
        "strong",
    ];

    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        if rest.starts_with('<') {
            if let Some((end, name, closing)) = tag_at(rest, &TAGS) {
                // A line break in markup is a line break in the body, and a
                // closing paragraph ends a line.
                if (name == "br" && !closing) || (name == "p" && closing) {
                    out.push('\n');
                }
                index += end;
                continue;
            }
        } else if rest.starts_with('&')
            && let Some((end, character)) = entity_at(rest)
        {
            out.push(character);
            index += end;
            continue;
        }

        let character = rest.chars().next().unwrap_or_default();
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// The length of a leading markup tag, its lowercase name and whether it is a
/// closing tag.
fn tag_at(text: &str, tags: &[&str]) -> Option<(usize, String, bool)> {
    let mut cursor = 1;
    let closing = text[cursor..].starts_with('/');
    if closing {
        cursor += 1;
    }
    let name_start = cursor;
    while let Some(character) = text[cursor..].chars().next() {
        if character.is_ascii_alphabetic() {
            cursor += 1;
        } else {
            break;
        }
    }
    let name = text[name_start..cursor].to_ascii_lowercase();
    if name.is_empty() || !tags.contains(&name.as_str()) {
        return None;
    }
    // Attributes are allowed, but a tag cannot contain another tag; that also
    // bounds how much text a failed match can swallow.
    let end = text[cursor..].find('>')?;
    if end > 200 || text[cursor..cursor + end].contains('<') {
        return None;
    }
    Some((cursor + end + 1, name, closing))
}

/// Decode a named or numeric XML entity at the start of `text`.
fn entity_at(text: &str) -> Option<(usize, char)> {
    let end = text.find(';')?;
    if end > 12 {
        return None;
    }
    let entity = &text[1..end];
    let character = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let number = entity.strip_prefix('#')?;
            let value = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse::<u32>().ok()?,
            };
            char::from_u32(value)?
        }
    };
    Some((end + 1, character))
}

fn variant_string(value: Option<&OwnedVariant>) -> Option<String> {
    match value.map(|value| &**value)? {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        Variant::U8(number) => Some(number.to_string()),
        Variant::U32(number) => Some(number.to_string()),
        Variant::I32(number) => Some(number.to_string()),
        Variant::Bool(flag) => Some(flag.to_string()),
        Variant::F64(number) => Some(number.to_string()),
        _ => None,
    }
}

fn variant_string_list(value: &OwnedVariant) -> Option<Vec<String>> {
    match &**value {
        Variant::Array(items) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    Variant::Str(text) => Some(text.as_str().to_owned()),
                    _ => None,
                })
                .collect(),
        ),
        Variant::Str(text) => Some(vec![text.as_str().to_owned()]),
        _ => None,
    }
}

/// A GNotification's `actions`: `a(ssa{sv})` buttons of label, action name
/// and target. Flattened into the key/label pairs the rest of braid uses; the
/// flat string list is accepted too, for callers that send the simple shape.
fn variant_button_list(value: &OwnedVariant) -> Option<Vec<String>> {
    let Variant::Array(items) = &**value else {
        return variant_string_list(value);
    };
    let mut flat = Vec::new();
    for item in items.iter() {
        match item {
            Variant::Str(text) => flat.push(text.as_str().to_owned()),
            Variant::Structure(structure) => {
                if let [Variant::Str(label), Variant::Str(action), ..] = structure.fields() {
                    flat.push(action.as_str().to_owned());
                    flat.push(label.as_str().to_owned());
                }
            }
            _ => {}
        }
    }
    Some(flat)
}

/// Decode a `g_icon_serialize` variant, the shape `GNotification` uses.
fn variant_icon(value: &Variant<'_>) -> Option<NotificationIcon> {
    match value {
        Variant::Str(text) => NotificationIcon::resolve(text),
        Variant::Structure(structure) => {
            let fields = structure.fields();
            let kind = plain_string(fields.first()?)?;
            // `g_icon_serialize` produces `(sv)`, so the payload is usually
            // wrapped in a variant.
            let payload = unvariant(fields.get(1)?);
            match kind.as_str() {
                "themed" => plain_string_list(payload)
                    .and_then(|names| names.first().cloned())
                    .and_then(|name| NotificationIcon::resolve(&name)),
                "file" => {
                    let path = match payload {
                        Variant::Str(text) => text.as_str().to_owned(),
                        // Filenames travel as a NUL-terminated byte string.
                        other => {
                            let bytes = byte_array(other)?;
                            let end =
                                bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
                            String::from_utf8_lossy(&bytes[..end]).into_owned()
                        }
                    };
                    NotificationIcon::resolve(&path)
                }
                "bytes" => byte_array(payload).map(NotificationIcon::Bytes),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The value inside a variant, or the value itself.
fn unvariant<'a>(value: &'a Variant<'a>) -> &'a Variant<'a> {
    match value {
        Variant::Variant(inner) => inner,
        other => other,
    }
}

fn byte_array(value: &Variant<'_>) -> Option<Vec<u8>> {
    let value = unvariant(value);
    let Variant::Array(items) = value else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(|item| match unvariant(item) {
                Variant::U8(byte) => Some(*byte),
                _ => None,
            })
            .collect(),
    )
}

fn plain_string(value: &Variant<'_>) -> Option<String> {
    match value {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

fn plain_string_list(value: &Variant<'_>) -> Option<Vec<String>> {
    match value {
        Variant::Array(items) => Some(items.iter().filter_map(|item| plain_string(item)).collect()),
        Variant::Str(text) => Some(vec![text.as_str().to_owned()]),
        _ => None,
    }
}

/// The current time in the milliseconds the protocol's `time` member uses.
fn braid_time_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or_default()
}

/// A notification to show through the desktop's notification server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayNotification {
    /// Application name.
    pub app_name: String,
    /// Summary line.
    pub summary: String,
    /// Body text.
    pub body: String,
    /// Attached image.
    pub icon: Option<NotificationIcon>,
    /// Action buttons.
    pub actions: Vec<Action>,
    /// Suppress the notification sound.
    pub silent: bool,
    /// A themed sound to play, e.g. `message-new-instant`.
    ///
    /// Ignored by servers that do not understand `sound-name`; the freedesktop
    /// spec makes it a hint rather than a requirement.
    pub sound_name: Option<String>,
    /// A sound file to play instead of a themed sound.
    pub sound_file: Option<PathBuf>,
    /// Urgency, 0 (low) through 2 (critical).
    pub urgency: u8,
    /// Notification category.
    pub category: Option<String>,
}

/// Shows notifications through the desktop's notification server.
///
/// Used as the fallback for phone-to-desktop mirroring when the GNOME Shell
/// extension is not running. When it is, `dev.braid.Shell1` is used instead so
/// a notification can carry inline-reply widgets and route a dismissal back to
/// the phone.
#[derive(Debug, Clone)]
pub struct NotificationSender {
    connection: Connection,
}

impl NotificationSender {
    /// Connect to the session bus.
    pub async fn connect() -> Result<Self> {
        Ok(Self { connection: Connection::session().await? })
    }

    /// The bus connection, for a caller that also wants to watch signals.
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    /// Close a mirrored desktop notification by the id braid gave it.
    ///
    /// Mirrored notifications are named after the surface that shows them
    /// (`fdo|<app>|<server id>` or `gtk|<app>|<id>`), so a dismissal coming
    /// from the phone can take the same entry out of the desktop's tray.
    /// Returns whether the id named a notification this can close.
    pub async fn close_mirrored(&self, id: &str) -> Result<bool> {
        if let Some(rest) = id.strip_prefix("fdo|") {
            let Some((_, server)) = rest.rsplit_once('|') else {
                return Ok(false);
            };
            let server: u32 = server.parse().context("a freedesktop notification id")?;
            self.connection
                .call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "CloseNotification",
                    &(server,),
                )
                .await
                .context("closing a freedesktop notification")?;
            return Ok(true);
        }
        if let Some(rest) = id.strip_prefix("gtk|") {
            let Some((application, notification)) = rest.split_once('|') else {
                return Ok(false);
            };
            self.connection
                .call_method(
                    Some("org.gtk.Notifications"),
                    "/org/gtk/Notifications",
                    Some("org.gtk.Notifications"),
                    "RemoveNotification",
                    &(application, notification),
                )
                .await
                .context("removing a GNotification")?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Show a notification and return the server's id.
    pub async fn show(&self, notification: &DisplayNotification) -> Result<u32> {
        let mut hints: HashMap<&str, Variant<'_>> = HashMap::new();
        // The daemon monitors this interface to mirror other applications'
        // notifications to phones. Its own calls must be recognisable so they
        // are not mirrored back.
        hints.insert(BRAID_ORIGIN_HINT, Variant::Bool(true));
        if notification.silent {
            hints.insert("suppress-sound", Variant::Bool(true));
        } else if let Some(name) = notification.sound_name.as_deref() {
            hints.insert("sound-name", Variant::Str(name.into()));
        }
        if let Some(path) = notification.sound_file.as_deref() {
            hints.insert("sound-file", Variant::Str(path.to_string_lossy().into_owned().into()));
        }
        hints.insert("urgency", Variant::U8(notification.urgency));
        if let Some(category) = notification.category.as_deref() {
            hints.insert("category", Variant::Str(category.into()));
        }
        let (icon_name, icon_path) = match &notification.icon {
            Some(NotificationIcon::File(path)) => {
                let path = path.to_string_lossy().into_owned();
                (path.clone(), Some(path))
            }
            Some(NotificationIcon::Themed(name)) => (name.clone(), None),
            // The freedesktop call has no inline-image argument, so bytes are
            // served from a file the way `image-path` expects. Without this a
            // call whose caller photo braid already decoded would show the
            // server's generic icon.
            Some(NotificationIcon::Bytes(bytes)) => {
                (String::new(), image_file(bytes).map(|path| path.to_string_lossy().into_owned()))
            }
            None => (String::new(), None),
        };
        if let Some(path) = icon_path.as_deref() {
            hints.insert("image-path", Variant::Str(path.into()));
        }

        let flat_actions: Vec<&str> = notification
            .actions
            .iter()
            .flat_map(|action| [action.key.as_str(), action.label.as_str()])
            .collect();

        // GNOME's daemon reads the body as markup; braid's text is plain.
        let summary = escape_markup(&notification.summary);
        let body = escape_markup(&notification.body);

        let reply = self
            .connection
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    notification.app_name.as_str(),
                    // Replacing an arbitrary id risks hiding an unrelated
                    // notification; every mirrored notification is new.
                    0u32,
                    icon_name.as_str(),
                    summary.as_str(),
                    body.as_str(),
                    &flat_actions[..],
                    &hints,
                    -1i32,
                ),
            )
            .await?;

        Ok(reply.body().deserialize::<u32>().unwrap_or(0))
    }

    /// Show a notification and return its id.
    pub async fn send(
        &self,
        app_name: &str,
        summary: &str,
        body: &str,
        actions: &[Action],
        silent: bool,
    ) -> Result<u32> {
        let notification = DisplayNotification {
            app_name: app_name.to_owned(),
            summary: summary.to_owned(),
            body: body.to_owned(),
            actions: actions.to_vec(),
            silent,
            sound_name: (!silent).then(|| DEFAULT_NOTIFICATION_SOUND.to_owned()),
            urgency: if silent { 0 } else { 1 },
            ..DisplayNotification::default()
        };
        self.show(&notification).await
    }

    /// Withdraw a notification by id.
    pub async fn close(&self, id: u32) -> Result<()> {
        self.connection
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "CloseNotification",
                &(id,),
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Structure;

    fn notify_message(app_name: &str) -> Message {
        let hints: HashMap<String, Variant<'_>> = HashMap::new();
        Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&(
                app_name,
                0u32,
                "dialog-information",
                "Title",
                "Body text",
                vec!["reply", "Reply", "mute", "Mute"],
                hints,
                -1i32,
            ))
            .unwrap()
    }

    #[test]
    fn parses_an_fdo_notification() {
        let notification = parse_message(&notify_message("Signal")).unwrap();
        assert_eq!(notification.app_name, "Signal");
        assert_eq!(notification.summary, "Title");
        assert_eq!(notification.body, "Body text");
        assert_eq!(notification.ticker(), "Title: Body text");
        assert_eq!(notification.actions.len(), 2);
        assert_eq!(notification.actions[0].key, "reply");
        assert_eq!(notification.actions[0].label, "Reply");
        assert_eq!(notification.actions[1].key, "mute");
        assert!(!notification.silent);
        assert!(notification.is_clearable);
        assert!(notification.id.starts_with("fdo|Signal|"));
    }

    #[test]
    fn parses_urgency_and_a_silent_hint() {
        let mut hints: HashMap<String, Variant<'_>> = HashMap::new();
        hints.insert("suppress-sound".into(), Variant::Bool(true));
        hints.insert("urgency".into(), Variant::U8(2));
        hints.insert("category".into(), Variant::Str("im.received".into()));

        let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&("Signal", 0u32, "", "Title", "Body", Vec::<String>::new(), hints, -1i32))
            .unwrap();

        let notification = parse_message(&message).unwrap();
        assert!(notification.silent);
        assert_eq!(notification.urgency, 2);
        assert_eq!(notification.category.as_deref(), Some("im.received"));
        assert_eq!(notification.hints.get("urgency").map(String::as_str), Some("2"));
    }

    #[test]
    fn every_desktop_notification_can_be_cleared_by_the_phone() {
        // `expire_timeout` only controls the server's own timeout; a
        // notification that never expires is still closeable by name.
        let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&(
                "Signal",
                0u32,
                "",
                "Title",
                "Body",
                Vec::<String>::new(),
                HashMap::<String, Variant<'_>>::new(),
                0i32,
            ))
            .unwrap();

        assert!(parse_message(&message).unwrap().is_clearable);
    }

    #[test]
    fn ignores_braids_own_notifications() {
        assert!(parse_message(&notify_message("Braid")).is_none());
        assert!(parse_message(&notify_message("braid-app")).is_none());
        assert!(parse_message(&notify_message("Signal")).is_some());
    }

    #[test]
    fn ignores_marked_notifications_whatever_the_application_is() {
        // The freedesktop fallback shows a phone notification under the phone
        // application's name, so the marker has to be authoritative.
        let mut hints: HashMap<String, Variant<'_>> = HashMap::new();
        hints.insert(BRAID_ORIGIN_HINT.into(), Variant::Bool(true));
        let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&("Signal", 0u32, "", "Alice", "Hi", Vec::<String>::new(), hints, -1i32))
            .unwrap();

        assert!(parse_message(&message).is_none());
    }

    #[test]
    fn parses_a_gtk_notification() {
        let buttons = vec![
            ("Open", "open", HashMap::<String, Variant<'_>>::new()),
            ("Dismiss", "dismiss", HashMap::<String, Variant<'_>>::new()),
        ];
        let mut fields: HashMap<String, Variant<'_>> = HashMap::new();
        fields.insert("title".into(), Variant::from("Title"));
        fields.insert("body".into(), Variant::from("Body"));
        fields.insert("actions".into(), Variant::Array(zbus::Array::from(buttons)));
        fields.insert("priority".into(), Variant::from("high"));
        fields.insert("category".into(), Variant::from("im.received"));

        let message = Message::method_call("/org/gtk/Notifications", "AddNotification")
            .interface("org.gtk.Notifications")
            .build(&("org.example.App", "notif-1", fields))
            .unwrap();

        let notification = parse_message(&message).unwrap();
        assert_eq!(notification.app_name, "org.example.App");
        assert_eq!(notification.id, "gtk|org.example.App|notif-1");
        assert_eq!(notification.summary, "Title");
        assert_eq!(notification.body, "Body");
        assert_eq!(notification.actions[1].key, "dismiss");
        assert_eq!(notification.actions[1].label, "Dismiss");
        assert_eq!(notification.urgency, 2);
        assert_eq!(notification.category.as_deref(), Some("im.received"));
        assert!(!notification.silent);
    }

    #[test]
    fn ignores_unrelated_messages() {
        let message = Message::method_call("/org/example", "Something")
            .interface("org.example.Interface")
            .build(&())
            .unwrap();
        assert!(parse_message(&message).is_none());
    }

    #[test]
    fn parses_an_image_data_hint() {
        // Two RGBA pixels per row, row stride 8.
        let pixels: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, //
            0, 0, 255, 255, 255, 255, 0, 255,
        ];
        let mut hints: HashMap<String, Variant<'_>> = HashMap::new();
        hints.insert(
            "image-data".into(),
            Variant::Structure(Structure::from((2i32, 2i32, 8i32, true, 8i32, 4i32, pixels))),
        );

        let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&("Signal", 0u32, "", "Title", "Body", Vec::<String>::new(), hints, -1i32))
            .unwrap();

        let notification = parse_message(&message).unwrap();
        let NotificationIcon::Bytes(png_bytes) = notification.icon.unwrap() else {
            panic!("image-data must become an encoded image");
        };
        assert_eq!(&png_bytes[..8], b"\x89PNG\r\n\x1a\n", "the payload must be a PNG");

        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buffer = vec![0; reader.output_buffer_size().expect("a frame buffer size")];
        let info = reader.next_frame(&mut buffer).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(info.color_type, png::ColorType::Rgba);
    }

    #[test]
    fn image_data_wins_over_image_path() {
        let mut hints: HashMap<String, Variant<'_>> = HashMap::new();
        hints.insert("image-path".into(), Variant::from("/tmp/not-a-real-icon.png"));
        hints.insert(
            "image-data".into(),
            Variant::Structure(Structure::from((
                1i32,
                1i32,
                3i32,
                false,
                8i32,
                3i32,
                vec![1u8, 2, 3],
            ))),
        );

        let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&("Signal", 0u32, "", "Title", "Body", Vec::<String>::new(), hints, -1i32))
            .unwrap();

        assert!(matches!(parse_message(&message).unwrap().icon, Some(NotificationIcon::Bytes(_))));
    }

    #[test]
    fn markup_is_stripped_for_the_phone() {
        let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
            .interface("org.freedesktop.Notifications")
            .build(&(
                "Builder",
                0u32,
                "",
                "<b>Build</b> failed",
                "Open <a href=\"https://ci.example\">the log</a> &amp; retry\n5 < 6",
                Vec::<String>::new(),
                HashMap::<String, Variant<'_>>::new(),
                -1i32,
            ))
            .unwrap();

        let notification = parse_message(&message).unwrap();
        assert_eq!(notification.summary, "Build failed");
        assert_eq!(notification.body, "Open the log & retry\n5 < 6");
    }

    #[test]
    fn strips_markup_without_mangling_plain_text() {
        assert_eq!(strip_markup("<i>hi</i><br>there"), "hi\nthere");
        assert_eq!(strip_markup("a < b > c"), "a < b > c");
        assert_eq!(strip_markup("A&#32;B &#x21; C"), "A B ! C");
        assert_eq!(strip_markup("&unknown; &amp;"), "&unknown; &");
        assert_eq!(strip_markup("no markup"), "no markup");
    }

    #[test]
    fn decodes_a_variant_wrapped_gicon() {
        use zbus::Structure;

        let bytes = Variant::from(vec![1u8, 2, 3]);
        let icon =
            Variant::Structure(Structure::from(("bytes", Variant::Variant(Box::new(bytes)))));
        match variant_icon(&icon) {
            Some(NotificationIcon::Bytes(bytes)) => assert_eq!(bytes, vec![1, 2, 3]),
            other => panic!("unexpected icon {other:?}"),
        }
    }

    #[test]
    fn unknown_application_ids_are_shown_verbatim() {
        assert_eq!(application_name("dev.braid.NoSuchApplication"), "dev.braid.NoSuchApplication");
    }

    #[test]
    fn escaping_markup_keeps_plain_text_visible() {
        assert_eq!(escape_markup("1 < 2 & 3 > 2"), "1 &lt; 2 &amp; 3 &gt; 2");
        assert_eq!(escape_markup("plain"), "plain");
        // Already escaped text must not be escaped twice by the parser.
        assert_eq!(strip_markup(&escape_markup("a & b <c>")), "a & b <c>");
    }

    #[test]
    fn image_encoding_rejects_impossible_pixels() {
        assert!(encode_png(0, 1, 3, 3, &[]).is_none());
        assert!(encode_png(1, 1, 2, 3, &[0, 0, 0]).is_none(), "stride is too small");
        assert!(encode_png(1, 1, 3, 2, &[0, 0, 0]).is_none(), "two channels are not RGB");
    }

    #[test]
    fn action_pairs_tolerate_an_odd_count() {
        let actions = pair_actions(&["a".into(), "A".into(), "b".into()]);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[1].key, "b");
        assert_eq!(actions[1].label, "b");
    }

    #[test]
    fn silent_is_read_from_hints() {
        let mut hints: HashMap<String, OwnedVariant> = HashMap::new();
        hints.insert("suppress-sound".into(), OwnedVariant::try_from(Variant::Bool(true)).unwrap());
        assert!(hint_is_true(&hints, "suppress-sound"));
        assert!(!hint_is_true(&hints, "urgent"));
    }
}
