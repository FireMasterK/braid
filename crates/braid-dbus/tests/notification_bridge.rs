//! The notification bridge against a real session bus.
//!
//! `DesktopNotifications` is the seam between phone notifications and the
//! desktop. It has two backends, and both are exercised here:
//!
//! * the GNOME Shell extension's message tray, which carries inline replies
//!   and reports dismissals; and
//! * `org.freedesktop.Notifications`, whose `ActionInvoked` and
//!   `NotificationClosed` signals have to be routed back to the phone.
//!
//! The tests need `DBUS_SESSION_BUS_ADDRESS` and an unowned
//! `dev.braid.Shell` / `org.freedesktop.Notifications`; without them they skip,
//! because a build machine has no session. Run them under
//! `dbus-run-session -- cargo test -p braid-dbus --test notification_bridge`
//! to give them a bus of their own.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use braid_core::{NotificationBridge, NotificationView};
use braid_dbus::{DesktopNotifications, NotificationCall};
use braid_desktop::Action;
use zbus::Connection;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::{OwnedVariant, Variant};

/// How long a signal or call may take to arrive.
const PATIENCE: Duration = Duration::from_secs(5);

/// One bus test at a time: they both need names no real session owns.
fn bus_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn session_bus() -> Option<Connection> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        eprintln!("no session bus; skipping the notification bridge test");
        return None;
    }
    match Connection::session().await {
        Ok(connection) => Some(connection),
        Err(error) => {
            eprintln!("no session bus ({error}); skipping the notification bridge test");
            None
        }
    }
}

/// Claim a name, or report that something else already owns it.
async fn claim(connection: &Connection, name: &str) -> bool {
    let reply = connection.request_name_with_flags(name, RequestNameFlags::DO_NOT_QUEUE).await;
    matches!(reply, Ok(RequestNameReply::PrimaryOwner))
}

/// The Shell extension's side of `dev.braid.Shell1`.
#[derive(Debug, Default, Clone)]
struct FakeShell {
    state: Arc<ShellState>,
}

#[derive(Debug, Default)]
struct ShellState {
    shown: Mutex<Vec<HashMap<String, OwnedVariant>>>,
    withdrawn: Mutex<Vec<String>>,
    next_token: AtomicU32,
}

#[zbus::interface(name = "dev.braid.Shell1")]
impl FakeShell {
    async fn show_notification(&self, notification: HashMap<String, OwnedVariant>) -> String {
        self.state.shown.lock().unwrap().push(notification);
        format!("token-{}", self.state.next_token.fetch_add(1, Ordering::Relaxed) + 1)
    }

    async fn withdraw_notification(&self, token: String) {
        self.state.withdrawn.lock().unwrap().push(token);
    }
}

/// A minimal `org.freedesktop.Notifications` server.
#[derive(Debug, Default, Clone)]
struct FakeServer {
    state: Arc<ServerState>,
}

#[derive(Debug, Default)]
struct ServerState {
    next_id: AtomicU32,
    closed: Mutex<Vec<u32>>,
    shown: Mutex<Vec<Shown>>,
}

/// One `Notify` call, as the server received it.
#[derive(Debug, Clone)]
struct Shown {
    app_name: String,
    summary: String,
    body: String,
    actions: Vec<String>,
    hints: HashMap<String, OwnedVariant>,
    timeout: i32,
}

impl Shown {
    fn hint_str(&self, key: &str) -> Option<String> {
        match self.hints.get(key).map(|value| &**value)? {
            Variant::Str(text) => Some(text.as_str().to_owned()),
            _ => None,
        }
    }

    fn hint_u8(&self, key: &str) -> Option<u8> {
        match self.hints.get(key).map(|value| &**value)? {
            Variant::U8(number) => Some(*number),
            _ => None,
        }
    }

    fn hint_bool(&self, key: &str) -> Option<bool> {
        match self.hints.get(key).map(|value| &**value)? {
            Variant::Bool(flag) => Some(*flag),
            _ => None,
        }
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeServer {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        _replaces_id: u32,
        _app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        timeout: i32,
    ) -> u32 {
        self.state.shown.lock().unwrap().push(Shown {
            app_name,
            summary,
            body,
            actions,
            hints,
            timeout,
        });
        self.state.next_id.fetch_add(1, Ordering::Relaxed) + 40
    }

    async fn close_notification(&self, id: u32) {
        self.state.closed.lock().unwrap().push(id);
    }

    async fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into()]
    }

    async fn get_server_information(&self) -> (String, String, String, String) {
        ("braid-test".into(), "braid".into(), "1.0".into(), "1.2".into())
    }
}

fn dictionary_text(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Option<String> {
    match dictionary.get(key).map(|value| &**value)? {
        Variant::Str(text) => Some(text.as_str().to_owned()),
        _ => None,
    }
}

fn dictionary_bool(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Option<bool> {
    match dictionary.get(key).map(|value| &**value)? {
        Variant::Bool(flag) => Some(*flag),
        _ => None,
    }
}

fn dictionary_u8(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Option<u8> {
    match dictionary.get(key).map(|value| &**value)? {
        Variant::U8(number) => Some(*number),
        _ => None,
    }
}

fn dictionary_strings(dictionary: &HashMap<String, OwnedVariant>, key: &str) -> Vec<String> {
    match dictionary.get(key).map(|value| &**value) {
        Some(Variant::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Variant::Str(text) => Some(text.as_str().to_owned()),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn sample_view() -> NotificationView {
    NotificationView {
        device_id: "device-1".into(),
        remote_id: "0|com.example.messages|1".into(),
        app_name: "Messages".into(),
        title: "Alice".into(),
        body: "See you at six".into(),
        icon: Some(PathBuf::from("/tmp/braid-test-icon.png")),
        actions: vec![Action { key: "mark-read".into(), label: "Mark read".into() }],
        reply_id: Some("reply-1".into()),
        silent: true,
        urgency: 2,
        is_clearable: false,
        time: Some("1700000000000".into()),
    }
}

#[tokio::test]
async fn shell_bridge_carries_everything_the_tray_needs() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };

    let shell = FakeShell::default();
    connection
        .object_server()
        .at(braid_dbus::proxy::well_known::SHELL_PATH, shell.clone())
        .await
        .expect("exporting the fake Shell");
    if !claim(&connection, braid_dbus::proxy::well_known::SHELL_BUS_NAME).await {
        eprintln!("a Shell extension is already running; skipping the Shell bridge test");
        connection
            .object_server()
            .remove::<FakeShell, _>(braid_dbus::proxy::well_known::SHELL_PATH)
            .await
            .ok();
        return;
    }

    let bridge = DesktopNotifications::new(connection.clone(), Arc::new(AtomicBool::new(true)))
        .await
        .expect("building the notification bridge");
    let token = bridge.show(&sample_view()).await.expect("showing through the Shell");
    assert_eq!(token, "shell:token-1");

    let shown = shell.state.shown.lock().unwrap().pop().expect("the Shell received nothing");
    assert_eq!(dictionary_text(&shown, "device").as_deref(), Some("device-1"));
    assert_eq!(dictionary_text(&shown, "app").as_deref(), Some("Messages"));
    assert_eq!(dictionary_text(&shown, "title").as_deref(), Some("Alice"));
    assert_eq!(dictionary_text(&shown, "body").as_deref(), Some("See you at six"));
    assert_eq!(dictionary_text(&shown, "remoteId").as_deref(), Some("0|com.example.messages|1"));
    assert_eq!(dictionary_text(&shown, "replyId").as_deref(), Some("reply-1"));
    assert_eq!(dictionary_text(&shown, "icon").as_deref(), Some("/tmp/braid-test-icon.png"));
    assert_eq!(dictionary_text(&shown, "time").as_deref(), Some("1700000000000"));
    assert_eq!(dictionary_bool(&shown, "silent"), Some(true));
    assert_eq!(dictionary_bool(&shown, "clearable"), Some(false));
    assert_eq!(dictionary_u8(&shown, "urgency"), Some(2));
    assert_eq!(
        dictionary_strings(&shown, "actions"),
        vec!["mark-read".to_owned(), "Mark read".to_owned()]
    );

    bridge.close(&token).await.expect("withdrawing through the Shell");
    assert_eq!(*shell.state.withdrawn.lock().unwrap(), vec!["token-1".to_owned()]);

    connection
        .object_server()
        .remove::<FakeShell, _>(braid_dbus::proxy::well_known::SHELL_PATH)
        .await
        .ok();
    connection.release_name(braid_dbus::proxy::well_known::SHELL_BUS_NAME).await.ok();
}

#[tokio::test]
async fn freedesktop_actions_and_dismissals_reach_the_phone() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };

    let server = FakeServer::default();
    connection
        .object_server()
        .at("/org/freedesktop/Notifications", server.clone())
        .await
        .expect("exporting the fake notification server");
    if !claim(&connection, "org.freedesktop.Notifications").await {
        eprintln!("a notification server is already running; skipping the bridge test");
        connection
            .object_server()
            .remove::<FakeServer, _>("/org/freedesktop/Notifications")
            .await
            .ok();
        return;
    }

    let bridge = DesktopNotifications::new(connection.clone(), Arc::new(AtomicBool::new(false)))
        .await
        .expect("building the notification bridge");
    // Dismissals are only reported for notifications the phone lets the user
    // clear; the sample keeps the stricter setting for the Shell test.
    let mut view = sample_view();
    view.is_clearable = true;
    let token = bridge.show(&view).await.expect("showing through freedesktop");
    assert_eq!(token, "fdo:40");

    // The signal subscription is set up in the background.
    tokio::time::sleep(Duration::from_millis(200)).await;

    connection
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "ActionInvoked",
            &(40u32, "mark-read"),
        )
        .await
        .expect("emitting ActionInvoked");

    let call = tokio::time::timeout(PATIENCE, bridge.next_call())
        .await
        .expect("no notification call arrived")
        .expect("the bridge closed");
    assert_eq!(
        call,
        NotificationCall::Action {
            device_id: "device-1".into(),
            remote_id: "0|com.example.messages|1".into(),
            action: "mark-read".into(),
        }
    );

    connection
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "NotificationClosed",
            &(40u32, 2u32),
        )
        .await
        .expect("emitting NotificationClosed");

    let call = tokio::time::timeout(PATIENCE, bridge.next_call())
        .await
        .expect("no dismissal arrived")
        .expect("the bridge closed");
    assert_eq!(
        call,
        NotificationCall::Dismiss {
            device_id: "device-1".into(),
            remote_id: "0|com.example.messages|1".into(),
        }
    );

    // A withdrawal braid made itself must not look like the user dismissing
    // the notification, or the phone would lose an entry the user kept.
    let token = bridge.show(&view).await.expect("showing a second notification");
    assert_eq!(token, "fdo:41");
    bridge.close(&token).await.expect("closing the second notification");
    connection
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "NotificationClosed",
            &(41u32, 3u32),
        )
        .await
        .expect("emitting the closing signal");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), bridge.next_call()).await.is_err(),
        "braid's own withdrawal must not be reported to the phone"
    );
    assert_eq!(*server.state.closed.lock().unwrap(), vec![41u32]);

    connection.object_server().remove::<FakeServer, _>("/org/freedesktop/Notifications").await.ok();
    connection.release_name("org.freedesktop.Notifications").await.ok();
}

/// A phone notification shown through the freedesktop server keeps the phone
/// application's name, so the daemon's notification monitor cannot tell it
/// apart from a desktop application's. Without the marker, the monitor would
/// send it straight back to the phone that just sent it, which shows the same
/// message twice on the phone.
#[tokio::test]
async fn a_mirrored_phone_notification_is_marked_as_braids_own() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };

    let server = FakeServer::default();
    connection
        .object_server()
        .at("/org/freedesktop/Notifications", server.clone())
        .await
        .expect("exporting the fake notification server");
    if !claim(&connection, "org.freedesktop.Notifications").await {
        eprintln!("a notification server is already running; skipping the mirror test");
        connection
            .object_server()
            .remove::<FakeServer, _>("/org/freedesktop/Notifications")
            .await
            .ok();
        return;
    }

    // Without the Shell extension, phone notifications fall back to the
    // freedesktop server.
    let bridge = DesktopNotifications::new(connection.clone(), Arc::new(AtomicBool::new(false)))
        .await
        .expect("building the notification bridge");
    bridge.show(&sample_view()).await.expect("showing through freedesktop");

    let shown = server.state.shown.lock().unwrap().last().cloned().expect("a Notify call");
    assert_eq!(shown.app_name, "Messages", "the tray names the phone application");
    assert_eq!(
        shown.hint_bool("x-braid-origin"),
        Some(true),
        "the monitor must be able to recognise the call as braid's own"
    );

    connection.object_server().remove::<FakeServer, _>("/org/freedesktop/Notifications").await.ok();
    connection.release_name("org.freedesktop.Notifications").await.ok();
}

/// A Mute button on a call notification braid raised itself has to reach the
/// daemon, which is the only part that knows which phone the call belongs to.
#[tokio::test]
async fn call_notification_actions_reach_the_daemon() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };

    let server = FakeServer::default();
    connection
        .object_server()
        .at("/org/freedesktop/Notifications", server)
        .await
        .expect("exporting the fake notification server");
    if !claim(&connection, "org.freedesktop.Notifications").await {
        eprintln!("a notification server is already running; skipping the call action test");
        connection
            .object_server()
            .remove::<FakeServer, _>("/org/freedesktop/Notifications")
            .await
            .ok();
        return;
    }

    let mut actions =
        braid_dbus::watch_call_actions(connection.clone()).await.expect("watching actions");
    // The signal subscription is set up inside the watcher's proxy.
    tokio::time::sleep(Duration::from_millis(200)).await;

    connection
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "ActionInvoked",
            &(77u32, "mute"),
        )
        .await
        .expect("emitting ActionInvoked");

    let received = tokio::time::timeout(PATIENCE, actions.recv())
        .await
        .expect("the call action did not arrive")
        .expect("the watcher stopped");
    assert_eq!(received, (77, "mute".to_owned()));

    connection.object_server().remove::<FakeServer, _>("/org/freedesktop/Notifications").await.ok();
    connection.release_name("org.freedesktop.Notifications").await.ok();
}

/// A call braid raises through the desktop's notification server has to carry
/// everything the tray needs: the caller's photo, the urgency and the Mute
/// button. This is the path taken when the Shell extension is not running, so
/// it is the only place the photo can come from.
#[tokio::test]
async fn a_call_notification_carries_the_photo_and_mute_button() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };

    let server = FakeServer::default();
    connection
        .object_server()
        .at("/org/freedesktop/Notifications", server.clone())
        .await
        .expect("exporting the fake notification server");
    if !claim(&connection, "org.freedesktop.Notifications").await {
        eprintln!("a notification server is running; skipping the call notification test");
        connection
            .object_server()
            .remove::<FakeServer, _>("/org/freedesktop/Notifications")
            .await
            .ok();
        return;
    }

    let directory = std::env::temp_dir().join(format!("braid-call-notify-{}", std::process::id()));
    let mut services =
        braid_core::DesktopServices::null(directory).await.expect("in-memory desktop services");
    services.notifications =
        Some(Arc::new(braid_desktop::NotificationSender::connect().await.expect("a sender")));

    // A 1x1 PNG, as a phone would send it as `phoneThumbnail`.
    const PHOTO: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFBQIAX8jx0gAAAABJRU5ErkJggg==";

    let id = services
        .notify_call(
            "Alice",
            "Incoming call",
            Some(PHOTO),
            &[braid_desktop::Action { key: "mute".into(), label: "Mute".into() }],
            2,
            "x-braid.call",
        )
        .await;
    assert_ne!(id, 0, "the notification server must accept the call");

    let shown = server.state.shown.lock().unwrap().last().cloned().expect("a Notify call");
    assert_eq!(shown.app_name, "Braid");
    assert_eq!(shown.summary, "Alice", "the caller is the title");
    assert_eq!(shown.body, "Incoming call");
    assert_eq!(shown.actions, vec!["mute".to_owned(), "Mute".to_owned()]);
    assert_eq!(shown.hint_u8("urgency"), Some(2), "a ringing call is urgent");
    assert_eq!(shown.hint_str("category").as_deref(), Some("x-braid.call"));
    assert_eq!(shown.timeout, -1, "a call stays until it ends, it does not expire");

    let photo = shown.hint_str("image-path").expect("the caller photo has to reach the server");
    let bytes = std::fs::read(&photo).expect("reading the written caller photo");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "the photo must be the decoded PNG");

    connection.object_server().remove::<FakeServer, _>("/org/freedesktop/Notifications").await.ok();
    connection.release_name("org.freedesktop.Notifications").await.ok();
}
