//! Notifications against a real session bus.
//!
//! Two halves are exercised here:
//!
//! * **Watching.** Braid becomes a D-Bus monitor to learn about notifications
//!   other applications raise. The test raises one on a fake notification
//!   server and checks that braid decodes the icon, the hints and the removal
//!   signal.
//! * **Posting.** Braid shows phone notifications through
//!   `org.freedesktop.Notifications` when the Shell extension is absent. The
//!   fake server records the call so the wire shape (`sound-name`,
//!   `suppress-sound`, actions, urgency) can be checked.
//!
//! These need `DBUS_SESSION_BUS_ADDRESS` and an unowned
//! `org.freedesktop.Notifications`; without either they skip instead of
//! failing, because a build machine has no session. Run them under
//! `dbus-run-session -- cargo test -p braid-desktop --test notification_bus`
//! to give them a bus of their own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use braid_desktop::{
    Action, DisplayNotification, MonitorEvent, NotificationIcon, NotificationMonitor,
    NotificationSender, parse_message,
};
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::{Connection, Message};
use zbus::{OwnedVariant, Structure, Variant};

/// How long to wait for the bus, a signal or a notification.
const PATIENCE: Duration = Duration::from_secs(5);

/// Tests share one bus, and only one of them can own the notification
/// server's name. Holding this for the whole test keeps them from skipping or
/// stealing the name from each other.
fn bus_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// A session bus, or `None` when there is none to test against.
async fn session_bus() -> Option<Connection> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        eprintln!("no session bus; skipping the notification bus test");
        return None;
    }
    match Connection::session().await {
        Ok(connection) => Some(connection),
        Err(error) => {
            eprintln!("no session bus ({error}); skipping the notification bus test");
            None
        }
    }
}

/// One `Notify` call the fake server received.
#[derive(Debug, Clone)]
struct Shown {
    app_name: String,
    app_icon: String,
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
            Variant::U8(value) => Some(*value),
            _ => None,
        }
    }

    fn hint_bool(&self, key: &str) -> Option<bool> {
        match self.hints.get(key).map(|value| &**value)? {
            Variant::Bool(value) => Some(*value),
            _ => None,
        }
    }
}

/// A minimal `org.freedesktop.Notifications` server.
#[derive(Debug, Default, Clone)]
struct FakeServer {
    state: Arc<ServerState>,
}

#[derive(Debug, Default)]
struct ServerState {
    shown: Mutex<Vec<Shown>>,
    closed: Mutex<Vec<u32>>,
    next_id: AtomicU32,
}

impl FakeServer {
    /// Publish the fake server, unless a real one is already running.
    async fn start(connection: &Connection) -> Option<Self> {
        let server = Self::default();
        connection
            .object_server()
            .at("/org/freedesktop/Notifications", server.clone())
            .await
            .expect("exporting the fake notification server");

        let reply = match connection
            .request_name_with_flags(
                "org.freedesktop.Notifications",
                RequestNameFlags::DO_NOT_QUEUE,
            )
            .await
        {
            Ok(reply) => reply,
            // `DoNotQueue` turns an existing owner into this error rather than
            // a reply, which is the normal case on a desktop session.
            Err(zbus::Error::NameTaken) => RequestNameReply::Exists,
            Err(error) => panic!("requesting the notification server name: {error}"),
        };
        if reply != RequestNameReply::PrimaryOwner {
            connection
                .object_server()
                .remove::<Self, _>("/org/freedesktop/Notifications")
                .await
                .ok();
            eprintln!("a notification server is already running; skipping the bus test");
            return None;
        }
        Some(server)
    }

    fn last(&self) -> Shown {
        self.state
            .shown
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("the notification server received no call")
    }

    async fn stop(&self, connection: &Connection) {
        connection.object_server().remove::<Self, _>("/org/freedesktop/Notifications").await.ok();
        connection.release_name("org.freedesktop.Notifications").await.ok();
    }
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl FakeServer {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        _replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedVariant>,
        timeout: i32,
    ) -> u32 {
        self.state.shown.lock().unwrap().push(Shown {
            app_name,
            app_icon,
            summary,
            body,
            actions,
            hints,
            timeout,
        });
        self.state.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    async fn close_notification(&self, id: u32) {
        self.state.closed.lock().unwrap().push(id);
    }

    async fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "actions".into(), "icon-static".into()]
    }

    async fn get_server_information(&self) -> (String, String, String, String) {
        ("braid-test".into(), "braid".into(), "1.0".into(), "1.2".into())
    }
}

/// The `image-data` hint shape: `(iiibiiay)`.
fn image_data_hint(pixels: Vec<u8>) -> Variant<'static> {
    Variant::Structure(Structure::from((2i32, 2i32, 8i32, true, 8i32, 4i32, pixels)))
}

#[tokio::test]
async fn monitor_decodes_notifications_and_removals() {
    let _guard = bus_lock().lock().await;
    let Some(server_connection) = session_bus().await else {
        return;
    };
    let Some(server) = FakeServer::start(&server_connection).await else {
        return;
    };

    let mut monitor = NotificationMonitor::start().await.expect("becoming a monitor");

    let client = Connection::session().await.expect("a client connection");
    let pixels = vec![
        255, 0, 0, 255, 0, 255, 0, 255, //
        0, 0, 255, 255, 255, 255, 0, 255,
    ];
    let mut hints: HashMap<String, Variant<'_>> = HashMap::new();
    hints.insert("image-data".into(), image_data_hint(pixels));
    hints.insert("urgency".into(), Variant::U8(2));
    hints.insert("suppress-sound".into(), Variant::Bool(true));
    hints.insert("category".into(), Variant::Str("im.received".into()));

    let reply = client
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Signal",
                0u32,
                "",
                "Alice",
                "See you at six",
                vec!["mark-read".to_owned(), "Mark read".to_owned()],
                hints,
                -1i32,
            ),
        )
        .await
        .expect("sending the notification");
    let server_id: u32 = reply.body().deserialize().expect("the server's notification id");

    let event = tokio::time::timeout(PATIENCE, monitor.next())
        .await
        .expect("the monitor missed the notification")
        .expect("the monitor closed");
    let notification = match event {
        MonitorEvent::Added(notification) => notification,
        other => panic!("expected an added notification, got {other:?}"),
    };

    assert_eq!(notification.app_name, "Signal");
    assert_eq!(notification.summary, "Alice");
    assert_eq!(notification.body, "See you at six");
    assert_eq!(notification.actions.len(), 1);
    assert_eq!(notification.actions[0].key, "mark-read");
    assert_eq!(notification.actions[0].label, "Mark read");
    assert!(notification.silent);
    assert_eq!(notification.urgency, 2);
    assert_eq!(notification.category.as_deref(), Some("im.received"));
    assert!(notification.is_clearable);
    let NotificationIcon::Bytes(png) = notification.icon.expect("an icon") else {
        panic!("image-data must arrive as encoded bytes");
    };
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(server.last().summary, "Alice");

    // A dismissal on the desktop is reported to the phone through the same
    // monitor, keyed by the id braid invented for the notification.
    server_connection
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
            "NotificationClosed",
            &(server_id, 2u32),
        )
        .await
        .expect("emitting the close signal");

    let event = tokio::time::timeout(PATIENCE, monitor.next())
        .await
        .expect("the monitor missed the removal")
        .expect("the monitor closed");
    assert_eq!(event, MonitorEvent::Removed { id: notification.id });

    server.stop(&server_connection).await;
}

/// A phone notification is shown through the freedesktop server when the Shell
/// extension is absent. The monitor must not mistake that call for another
/// application's notification and send it back to the phone that just sent it,
/// which would show the same message twice on the phone.
#[tokio::test]
async fn braids_own_notifications_are_not_mirrored_back() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };
    let Some(server) = FakeServer::start(&connection).await else {
        return;
    };

    let mut monitor = NotificationMonitor::start().await.expect("becoming a monitor");
    let sender = NotificationSender::connect().await.expect("a sender");

    // The application name is the phone's, exactly as a mirrored notification
    // is shown; the marker is what identifies the call as braid's own.
    sender
        .show(&DisplayNotification {
            app_name: "Signal".into(),
            summary: "Alice".into(),
            body: "See you at six".into(),
            ..DisplayNotification::default()
        })
        .await
        .expect("showing a mirrored phone notification");

    assert_eq!(
        server.last().hint_bool("x-braid-origin"),
        Some(true),
        "braid's own notification must be identifiable on the bus"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), monitor.next()).await.is_err(),
        "a notification braid raised must not be mirrored back to the phone"
    );

    server.stop(&connection).await;
}

#[tokio::test]
async fn sender_posts_sound_actions_and_urgency() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };
    let Some(server) = FakeServer::start(&connection).await else {
        return;
    };
    let sender = NotificationSender::connect().await.expect("a sender");

    let id = sender
        .show(&DisplayNotification {
            app_name: "Signal".into(),
            summary: "Alice".into(),
            body: "See you at six".into(),
            actions: vec![Action { key: "mark-read".into(), label: "Mark read".into() }],
            silent: false,
            sound_name: Some("message-new-instant".into()),
            sound_file: None,
            urgency: 2,
            category: Some("im.received".into()),
            icon: None,
        })
        .await
        .expect("showing the notification");
    assert_eq!(id, 1);

    let shown = server.last();
    assert_eq!(shown.app_name, "Signal");
    assert_eq!(shown.app_icon, "", "the icon travels as a file hint, not a name");
    assert_eq!(shown.timeout, -1, "the server's own expiry policy applies");
    assert_eq!(shown.summary, "Alice");
    assert_eq!(shown.actions, vec!["mark-read".to_owned(), "Mark read".to_owned()]);
    assert_eq!(shown.hint_str("sound-name").as_deref(), Some("message-new-instant"));
    assert_eq!(shown.hint_u8("urgency"), Some(2));
    assert_eq!(shown.hint_str("category").as_deref(), Some("im.received"));
    assert!(!shown.hint_bool("suppress-sound").unwrap_or(false));

    sender
        .show(&DisplayNotification {
            app_name: "Signal".into(),
            summary: "Quiet".into(),
            body: "Hi".into(),
            silent: true,
            sound_name: Some("message-new-instant".into()),
            ..DisplayNotification::default()
        })
        .await
        .expect("showing a silent notification");

    let shown = server.last();
    assert_eq!(shown.hint_bool("suppress-sound"), Some(true));
    assert_eq!(shown.hint_str("sound-name"), None, "a silent notification has no sound");

    sender
        .show(&DisplayNotification {
            app_name: "Signal".into(),
            summary: "Q&A <now>".into(),
            body: "1 < 2 & 3 > 2".into(),
            ..DisplayNotification::default()
        })
        .await
        .expect("showing a notification with markup characters");

    let shown = server.last();
    assert_eq!(shown.summary, "Q&amp;A &lt;now&gt;");
    assert_eq!(shown.body, "1 &lt; 2 &amp; 3 &gt; 2");

    sender.close(1).await.expect("withdrawing the notification");
    server.stop(&connection).await;
}

#[tokio::test]
async fn closes_a_mirrored_notification_by_its_desktop_id() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };
    let Some(server) = FakeServer::start(&connection).await else {
        return;
    };
    let sender = NotificationSender::connect().await.expect("connecting to the bus");

    assert!(
        sender.close_mirrored("fdo|Messages|41").await.expect("closing the mirrored notification"),
        "an fdo id names a desktop notification"
    );
    assert_eq!(*server.state.closed.lock().unwrap(), vec![41u32]);

    assert!(
        !sender.close_mirrored("0|com.example|7").await.expect("ignoring a phone id"),
        "a phone notification id is not a desktop notification"
    );
    assert!(
        sender.close_mirrored("fdo|Messages|not-a-number").await.is_err(),
        "a malformed server id is an error, not a silent close"
    );

    server.stop(&connection).await;
}

#[tokio::test]
async fn sender_serves_an_in_memory_icon_from_a_file() {
    let _guard = bus_lock().lock().await;
    let Some(connection) = session_bus().await else {
        return;
    };
    let Some(server) = FakeServer::start(&connection).await else {
        return;
    };
    let sender = NotificationSender::connect().await.expect("a sender");

    // A call carries the phone's decoded contact photo as bytes. The
    // freedesktop call has no inline image argument, so braid has to hand the
    // server a path; dropping the bytes leaves the call without its photo.
    let photo = b"\x89PNG\r\n\x1a\nbraid-test-photo".to_vec();
    sender
        .show(&DisplayNotification {
            app_name: "braid".into(),
            summary: "Alice".into(),
            body: "Incoming call".into(),
            icon: Some(NotificationIcon::Bytes(photo.clone())),
            urgency: 2,
            ..DisplayNotification::default()
        })
        .await
        .expect("showing a call notification");

    let shown = server.last();
    let path = shown.hint_str("image-path").expect("an image-path hint for the caller photo");
    assert_eq!(std::fs::read(&path).expect("reading the written photo"), photo);

    // The same photo must reuse the file rather than littering the directory.
    sender
        .show(&DisplayNotification {
            app_name: "braid".into(),
            summary: "Alice".into(),
            body: "Ongoing call".into(),
            icon: Some(NotificationIcon::Bytes(photo)),
            ..DisplayNotification::default()
        })
        .await
        .expect("showing the answered call");
    assert_eq!(server.last().hint_str("image-path").as_deref(), Some(path.as_str()));

    server.stop(&connection).await;
}

#[test]
fn decodes_a_freedesktop_notify_message_directly() {
    let pixels = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let mut hints: HashMap<String, Variant<'_>> = HashMap::new();
    hints.insert(
        "image-data".into(),
        Variant::Structure(Structure::from((2i32, 2i32, 6i32, false, 8i32, 3i32, pixels))),
    );

    let message = Message::method_call("/org/freedesktop/Notifications", "Notify")
        .interface("org.freedesktop.Notifications")
        .build(&("Signal", 0u32, "", "Title", "Body", Vec::<String>::new(), hints, -1i32))
        .unwrap();

    let notification = parse_message(&message).expect("a decoded notification");
    assert!(matches!(notification.icon, Some(NotificationIcon::Bytes(_))));
}
